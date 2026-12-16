using Jellyfin.Data.Enums;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Model.Dto;
using MediaBrowser.Model.Entities;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

internal enum WatchChangePhase { Staging, Cutover, Restoring }
internal sealed record NativeWatchChange(Guid Id, string SeriesPath, NativeFeature[] Before, NativeFeature[] After,
    Dictionary<string, Guid> StableEpisodes, WatchChangePhase Phase, bool Transferred = false, Guid[]? MissingOriginals = null);

public sealed partial class NativeFranchiseMigration
{
    private static string WatchChangePath => Path.Combine(NativeLayoutState.Folder, "native-tv-pending.json");
    private readonly Dictionary<string, (DateTime Retry, string Reason)> watchRetry = new(StringComparer.Ordinal);
    private (DateTime Retry, string? Reason) watchRecovery;

    private static void EnsureNoWatchOrderChange()
    {
        if (File.Exists(MaintenanceJournal))
            throw new InvalidOperationException("Companion is updating a registered source. Let the automatic check finish it.");
        if (File.Exists(StorylineJournal))
            throw new InvalidOperationException("A native storyline update is in progress. Let the automatic check finish it.");
        if (File.Exists(WatchChangePath))
            throw new InvalidOperationException("A native watch-order update is in progress. Let the automatic check finish it.");
    }

    private static Video GetFeature(Series series, NativeFeature feature) =>
        series.GetExtras().OfType<Video>().SingleOrDefault(item => item.Path == feature.ExtraPath)
        ?? throw new InvalidOperationException("Jellyfin has not indexed the expected special feature under this series.");

    private Dictionary<string, Episode> RegularEpisodes(Series series) =>
        library.GetItemList(new InternalItemsQuery { ParentId = series.Id, Recursive = true,
            IsVirtualItem = false, IncludeItemTypes = [BaseItemKind.Episode] }).OfType<Episode>()
        .ToDictionary(item => item.Path, StringComparer.Ordinal);

    private bool PlayingSeries(NativeLayout layout) => sessions.Sessions.Any(session => session.NowPlayingItem is { } playing
        && library.GetItemById(playing.Id) is { } item && (item.Path == layout.SeriesPath
            || NativeViewBuilder.IsBelow(item.Path, layout.SeriesPath)
            || layout.Seasons.Any(season => NativeViewBuilder.IsBelow(item.Path, season.SourceFolder))));

    private async Task UpdateWatchOrder(FranchiseCatalog catalog, List<string> held, SyncPass pass, CancellationToken token)
    {
        foreach (var group in state.Registry().Groups.Where(group => group.Guide is not null))
        {
            var guide = group.Guide!;
            if (pass.DeferredMaintenance.Contains(guide.FranchiseId)) continue;
            var scope = Plugin.Instance.Configuration.AutomaticFranchiseIds;
            if (scope.Length != 0 && !scope.Contains(guide.FranchiseId, StringComparer.Ordinal)) continue;
            var enrolled = NativeWatchOrder.Enrolled(guide.FranchiseId);
            var before = group.Features ?? [];
            if (!enrolled && before.Length == 0) continue;
            try
            {
                if (catalog.Franchises.SingleOrDefault(item => item.FranchiseId == guide.FranchiseId) is not { } published
                    || (enrolled && !SameGuide(guide, published)))
                    throw new InvalidOperationException("The registered guide does not match the current Ryokan catalog.");
                var after = enrolled ? NativeWatchOrder.Desired(published, group) : [];
                if (after.SequenceEqual(before))
                {
                    VerifyNative(group.Layout);
                    watchRetry.Remove(guide.FranchiseId);
                    continue;
                }
                if (watchRetry.TryGetValue(guide.FranchiseId, out var hold) && DateTime.UtcNow < hold.Retry)
                {
                    pass.Report(guide, SyncProblem.WatchOrder);
                    held.Add(hold.Reason);
                    continue;
                }
                if (PlayingSeries(group.Layout)) { pass.Report(guide, SyncProblem.Playback); continue; }
                CheckWatchSources(group.Layout);
                var series = FindGroup(group.Layout) ?? throw new InvalidOperationException("The native series is unavailable.");
                VerifyNative(group.Layout);
                var regular = RegularEpisodes(series);
                foreach (var feature in after.Except(before))
                {
                    var episode = regular[feature.EpisodePath];
                    if (library.GetItemById(episode.ParentId) is not Season season
                        || users.GetUsers().Any(user => series.IsVisible(user) && !(season.IsVisible(user) && episode.IsVisible(user))))
                        throw new InvalidOperationException("The bonus has a narrower audience than the series and needs a separate access review.");
                }
                var affected = before.Union(after).Select(feature => feature.EpisodePath).ToHashSet(StringComparer.Ordinal);
                var stable = regular.Where(pair => !affected.Contains(pair.Key))
                    .ToDictionary(pair => pair.Key, pair => pair.Value.Id, StringComparer.Ordinal);
                var change = new NativeWatchChange(Guid.NewGuid(), group.Layout.SeriesPath, before, after, stable, WatchChangePhase.Staging);
                CheckFeaturePaths(group.Layout, change);
                foreach (var feature in after.Except(before))
                    if (FeatureLinks(feature).Any(link => Exists(link.Target)))
                        throw new InvalidOperationException("A file already occupies a proposed special feature path.");
                NativeLayoutState.WriteJson(WatchChangePath, change);
                try
                {
                    await FinishWatchChange(change, token).ConfigureAwait(false);
                }
                catch (Exception error) when (error is InvalidOperationException or IOException or UnauthorizedAccessException)
                {
                    watchRetry[guide.FranchiseId] = (DateTime.UtcNow + AutomaticFranchiseUpdates.CatchUpInterval,
                        $"{guide.Title} (native TV): {error.Message}");
                    throw;
                }
                if (File.Exists(WatchChangePath)) break;
            }
            catch (Exception error) when (error is InvalidOperationException or IOException or UnauthorizedAccessException)
            {
                pass.Report(guide, SyncProblem.WatchOrder);
                held.Add($"{guide.Title} (native TV): {error.Message}");
                if (File.Exists(WatchChangePath)) break;
            }
        }
    }

    private static bool SameGuide(FranchiseGuide left, FranchiseGuide right) =>
        System.Text.Json.JsonSerializer.Serialize(left, FranchiseGuide.JsonOptions)
        == System.Text.Json.JsonSerializer.Serialize(right, FranchiseGuide.JsonOptions);

    private void VerifyWatchIntent(NativeRegistration group, NativeWatchChange change)
    {
        var guideId = group.Guide!.FranchiseId;
        var root = NativeLibraryPlan.FindSource(Library().Locations)
            ?? throw new InvalidOperationException("Ryokan's source catalog is unavailable.");
        var guide = FranchiseCatalog.Read(Path.Combine(root, FranchiseCatalog.FileName)).Franchises
            .SingleOrDefault(item => item.FranchiseId == guideId);
        var config = Plugin.Instance.Configuration;
        if (guide is null || !config.EnableAutomaticUpdates || config.PreviewFranchiseIds.Length != 0
            || (config.AutomaticFranchiseIds.Length > 0 && !config.AutomaticFranchiseIds.Contains(guideId, StringComparer.Ordinal)))
            throw new InvalidOperationException("The franchise or its automatic-update scope changed during the scan.");
        NativeFeature[] desired = NativeWatchOrder.Enrolled(guideId)
            ? NativeWatchOrder.Desired(guide, group with { Features = change.Before }) : [];
        if (!desired.SequenceEqual(change.After))
            throw new InvalidOperationException("The Ryokan watch route changed during the scan. Recheck the current guide.");
    }

    private static void CheckWatchSources(NativeLayout layout)
    {
        if (layout.Seasons.GroupBy(season => season.SourceFolder, StringComparer.Ordinal)
            .Any(group => !NativeViewBuilder.StillCoversSource(group.Key, group)))
            throw new InvalidOperationException("The source inventory changed. Wait for Jellyfin to index it.");
    }

    private static void CheckFeaturePaths(NativeLayout layout, NativeWatchChange change)
    {
        var directory = Path.Combine(layout.SeriesPath, "extras");
        if (!NativeViewBuilder.IsBelow(layout.SeriesPath, NativeLayoutState.LibraryPath)
            || new DirectoryInfo(layout.SeriesPath).LinkTarget is not null || new DirectoryInfo(directory).LinkTarget is not null)
            throw new InvalidOperationException("The native special features directory changed.");
        foreach (var feature in change.Before.Union(change.After))
        {
            var season = layout.Seasons.SingleOrDefault(item => item.AniListId == feature.ReleaseId);
            if (season?.Videos is not [var video] || video.TargetPath != feature.EpisodePath
                || !NativeViewBuilder.IsBelow(video.TargetPath, layout.SeriesPath) || Path.GetDirectoryName(feature.ExtraPath) != directory
                || !FranchiseGuide.IsPlainName(Path.GetFileName(feature.ExtraPath))
                || !File.Exists(video.TargetPath) || new FileInfo(video.TargetPath).LinkTarget != video.SourcePath)
                throw new InvalidOperationException("The file mapping for a native special feature changed.");
        }
    }

    private static IEnumerable<(string Source, string Target)> FeatureLinks(NativeFeature feature) =>
        NativeViewBuilder.Companions(feature.EpisodePath, Path.GetDirectoryName(feature.ExtraPath)!,
            Path.GetFileNameWithoutExtension(feature.ExtraPath)).Prepend((feature.EpisodePath, feature.ExtraPath));

    private static void SetFeatureLinks(IEnumerable<NativeFeature> features, bool present)
    {
        foreach (var feature in features)
        {
            foreach (var (source, target) in FeatureLinks(feature))
            {
                if (Exists(target))
                {
                    if (new FileInfo(target).LinkTarget != source)
                        throw new InvalidOperationException("A file at a special feature path belongs to another source.");
                    if (!present) File.Delete(target); // Unlink only our generated link.
                }
                else if (present)
                {
                    Directory.CreateDirectory(Path.GetDirectoryName(target)!);
                    File.CreateSymbolicLink(target, source);
                }
            }
        }
    }

    private void SetFeatureVisibility(string path, NativeFeature[] features)
    {
        var current = state.Registry();
        var existing = current.Groups.Single(group => group.Layout.SeriesPath == path);
        if ((existing.Features ?? []).SequenceEqual(features)) return;
        state.SaveRegistry(new NativeRegistry(Guid.NewGuid(), current.Groups.Select(group => group == existing
            ? group with { Features = features.Length == 0 ? null : features } : group).ToArray()));
    }

    private static string BaselinesPath(NativeLayout layout) =>
        Path.Combine(NativeLayoutState.Folder, "playback", layout.FranchiseId.Replace(':', '-') + "-native-tv.json");

    private static Dictionary<string, Guid> Baselines(NativeLayout layout) =>
        File.Exists(BaselinesPath(layout))
            ? FranchiseGuide.ReadJson<Dictionary<string, Guid>>(BaselinesPath(layout), 8 * 1024 * 1024) : [];

    private static Dictionary<(Guid, Guid), UpdateUserItemDataDto> PriorProgress(NativeLayout layout,
        IEnumerable<NativeFeature> changed, Dictionary<Guid, BaseItem> identities)
    {
        var baselines = Baselines(layout);
        var result = new Dictionary<(Guid, Guid), UpdateUserItemDataDto>();
        foreach (var batch in changed.Select(feature => baselines.GetValueOrDefault(feature.EpisodePath)).Where(id => id != Guid.Empty).Distinct())
        {
            foreach (var record in FranchiseGuide.ReadJson<PlaybackRecord[]>(PlaybackPath(batch), 64 * 1024 * 1024))
            {
                if (identities.TryGetValue(record.NativeId, out var reverse) && reverse.Id == record.OriginalId)
                    result[(record.UserId, reverse.Id)] = record.Data;
            }
        }
        return result;
    }

    private async Task FinishWatchChange(NativeWatchChange change, CancellationToken token)
    {
        var group = state.Find(change.SeriesPath) ?? throw new InvalidOperationException("The pending watch route has no registered series.");
        var series = FindGroup(group.Layout) ?? throw new InvalidOperationException("The registered series is not indexed.");
        if (PlayingSeries(group.Layout)) return;
        CheckFeaturePaths(group.Layout, change);
        var added = change.After.Except(change.Before).ToArray();
        var removed = change.Before.Except(change.After).ToArray();
        try
        {
            if (change.Phase == WatchChangePhase.Staging)
            {
                CheckWatchSources(group.Layout);
                SetFeatureLinks(added, true);
                SetFeatureVisibility(change.SeriesPath, change.Before.Intersect(change.After).ToArray());
                await ScanLibrary(token).ConfigureAwait(false);
                if (PlayingSeries(group.Layout)) return;
                series = FindGroup(group.Layout) ?? throw new InvalidOperationException("The staged series is not indexed.");
                var episodes = RegularEpisodes(series);
                var identities = new Dictionary<Guid, BaseItem>();
                foreach (var feature in added.Concat(removed))
                {
                    var extra = GetFeature(series, feature);
                    if (!episodes.TryGetValue(feature.EpisodePath, out var episode) || library.GetItemById(episode.ParentId) is not Season season)
                        throw new InvalidOperationException("The regular episode and the special feature must both be available.");
                    if (added.Contains(feature))
                    {
                        await CopyFeatureRestrictions(season, episode, extra, series, token).ConfigureAwait(false);
                        if (users.GetUsers().Any(viewer => HasHistory(Capture(userData.GetUserData(viewer, season)))))
                            throw new InvalidOperationException("The bonus season has its own saved user data. Review it before moving the episode.");
                        identities.Add(episode.Id, extra);
                    }
                    else identities.Add(extra.Id, episode);
                    CheckFeatureAccess(series, season, episode, extra);
                }
                TransferSnapshot(identities, token, change.Id, PriorProgress(group.Layout, added.Concat(removed), identities));
                CheckWatchSources(group.Layout);
                change = change with { Phase = WatchChangePhase.Cutover, Transferred = true };
                NativeLayoutState.WriteJson(WatchChangePath, change);
            }
            if (change.Phase == WatchChangePhase.Cutover)
            {
                if (PlayingSeries(group.Layout)) return;
                VerifyWatchIntent(group, change);
                var records = FranchiseGuide.ReadJson<PlaybackRecord[]>(PlaybackPath(change.Id), 64 * 1024 * 1024);
                foreach (var record in records)
                {
                    var viewer = users.GetUserById(record.UserId);
                    if (viewer is null || (library.GetItemById(record.OriginalId) is { } item
                        && !EqualProgress(Capture(userData.GetUserData(viewer, item)), record.Data)))
                        throw new InvalidOperationException("Original viewer data changed before the watch-order cutover.");
                }
                VerifyProgress(records);
                SetFeatureVisibility(change.SeriesPath, change.After);
                SetFeatureLinks(removed, false);
                await ScanLibrary(token).ConfigureAwait(false);
                VerifyNative(group.Layout);
                var current = RegularEpisodes(FindGroup(group.Layout)!);
                if (change.StableEpisodes.Any(pair => current.GetValueOrDefault(pair.Key)?.Id != pair.Value))
                    throw new InvalidOperationException("A main-route episode changed its Jellyfin item ID.");
                VerifyProgress(records);
                var baselines = Baselines(group.Layout);
                foreach (var feature in added.Concat(removed)) baselines[feature.EpisodePath] = change.Id;
                NativeLayoutState.WriteJson(BaselinesPath(group.Layout), baselines);
                File.Delete(WatchChangePath);
                log.LogInformation("Verified native TV watch order and saved playback for {Title}", group.Layout.Title);
                return;
            }
        }
        catch (Exception error) when (error is not OperationCanceledException)
        {
            // Keep the playable media and the receipt if a viewer starts watching during a scan.
            change = change with { Phase = WatchChangePhase.Restoring };
            NativeLayoutState.WriteJson(WatchChangePath, change);
            if (!PlayingSeries(group.Layout)) await RestoreWatchChange(change, group.Layout).ConfigureAwait(false);
            throw;
        }
        await RestoreWatchChange(change, group.Layout).ConfigureAwait(false);
    }

    private async Task CopyFeatureRestrictions(Season season, Episode episode, Video extra, Series series, CancellationToken token)
    {
        static string? Rating(string? seasonRating, string? episodeRating)
        {
            if (!string.IsNullOrEmpty(seasonRating) && !string.IsNullOrEmpty(episodeRating) && seasonRating != episodeRating)
                throw new InvalidOperationException("The optional episode and its season have different content ratings.");
            return string.IsNullOrEmpty(episodeRating) ? seasonRating : episodeRating;
        }
        extra.OfficialRating = Rating(season.OfficialRating, episode.OfficialRating);
        extra.CustomRating = Rating(season.CustomRating, episode.CustomRating);
        extra.Tags = season.Tags.Concat(episode.Tags).Distinct(StringComparer.OrdinalIgnoreCase).ToArray();
        extra.LockedFields = extra.LockedFields.Concat([MetadataField.Tags, MetadataField.OfficialRating]).Distinct().ToArray();
        await library.UpdateItemAsync(extra, series, ItemUpdateType.MetadataEdit, token).ConfigureAwait(false);
    }

    private void CheckFeatureAccess(Series series, Season season, Episode episode, Video extra)
    {
        var allowedTags = series.Tags.Concat(extra.Tags).ToHashSet(StringComparer.OrdinalIgnoreCase);
        bool Covered(string? value, string? parent, string? feature) =>
            string.IsNullOrEmpty(value) || value == parent || value == feature;
        if (new BaseItem[] { season, episode }.Any(item => !item.Tags.All(allowedTags.Contains)
            || !Covered(item.OfficialRating, series.OfficialRating, extra.OfficialRating)
            || !Covered(item.CustomRating, series.CustomRating, extra.CustomRating)))
            throw new InvalidOperationException("The optional release has viewing restrictions that its feature cannot preserve.");
        foreach (var viewer in users.GetUsers())
        {
            if (!series.IsVisible(viewer)) continue;
            if ((season.IsVisible(viewer) && episode.IsVisible(viewer)) != series.GetExtras(viewer).Any(item => item.Id == extra.Id))
                throw new InvalidOperationException("The optional feature would change a viewer's access.");
        }
    }

    private async Task RestoreWatchChange(NativeWatchChange change, NativeLayout layout)
    {
        var path = PlaybackPath(change.Id);
        var records = File.Exists(path) ? FranchiseGuide.ReadJson<PlaybackRecord[]>(path, 64 * 1024 * 1024) : [];
        if (change.MissingOriginals is null)
        {
            change = change with { MissingOriginals = records.Select(record => record.OriginalId).Distinct()
                .Where(id => library.GetItemById(id) is null).ToArray() };
            NativeLayoutState.WriteJson(WatchChangePath, change);
        }
        var added = change.After.Except(change.Before).ToArray();
        var removed = change.Before.Except(change.After).ToArray();
        // Make both identities visible before deciding whether a staged link can be withdrawn.
        // A new favorite, resume point, or reset on either copy must survive a recovery.
        SetFeatureLinks(removed, true);
        SetFeatureVisibility(change.SeriesPath, change.Before.Intersect(change.After).ToArray());
        await ScanLibrary(CancellationToken.None).ConfigureAwait(false);
        if (PlayingSeries(layout)) return;
        var series = FindGroup(layout) ?? throw new InvalidOperationException("The series is unavailable for recovery.");
        var normal = RegularEpisodes(series);
        var extras = series.GetExtras().ToDictionary(item => item.Path, StringComparer.Ordinal);
        var pairs = new Dictionary<Guid, BaseItem>();
        foreach (var feature in added.Concat(removed))
        {
            if (normal.TryGetValue(feature.EpisodePath, out var episode) && extras.TryGetValue(feature.ExtraPath, out var extra))
            {
                if (added.Contains(feature)) pairs.Add(episode.Id, extra);
                else pairs.Add(extra.Id, episode);
            }
            else if (records.Length > 0)
                throw new InvalidOperationException("Keep both items for review. One playback identity could not be restored.");
        }
        var baseline = PriorProgress(layout, added.Concat(removed), pairs);
        var captured = records.ToDictionary(record => (record.UserId, record.NativeId));
        foreach (var viewer in users.GetUsers())
        {
            foreach (var (id, target) in pairs)
            {
                var original = Capture(userData.GetUserData(viewer, library.GetItemById(id)!));
                var copy = Capture(userData.GetUserData(viewer, target));
                var key = (viewer.Id, target.Id);
                if (EqualProgress(original, copy) || (captured.TryGetValue(key, out var saved) && EqualProgress(copy, saved.Data))
                    || (baseline.TryGetValue(key, out var previous) && EqualProgress(copy, previous))
                    || (!change.Transferred && !HasHistory(copy))) continue;
                throw new InvalidOperationException("Both playback identities are available. Their viewer data changed independently and needs review.");
            }
        }
        // Only fill an empty re-created source. Keep any newer data on a surviving source.
        var restore = records.Where(record => change.MissingOriginals.Contains(record.OriginalId) && users.GetUserById(record.UserId) is { } viewer
            && library.GetItemById(record.OriginalId) is { } item && !HasHistory(Capture(userData.GetUserData(viewer, item)))).ToArray();
        RestoreProgress(restore);
        SetFeatureVisibility(change.SeriesPath, change.Before);
        SetFeatureLinks(added, false);
        await ScanLibrary(CancellationToken.None).ConfigureAwait(false);
        VerifyNative(layout);
        foreach (var record in restore)
            if (users.GetUserById(record.UserId) is not { } viewer || library.GetItemById(record.OriginalId) is not { } item
                || !EqualProgress(Capture(userData.GetUserData(viewer, item)), record.Data))
                throw new InvalidOperationException("The original viewer data still needs review after restoring the bonus.");
        File.Delete(WatchChangePath);
    }
}
