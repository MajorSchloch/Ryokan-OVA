using Jellyfin.Data.Enums;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Model.Dto;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

// The old series stays indexed while Jellyfin verifies the new one. Only the
// plugin's generated season directories are retired. Original media is never moved.
internal sealed record StorylineChange(Guid Id, Guid PreviousRevision, NativeRegistration Before,
    NativeRegistration Remaining, NativeRegistration Child, bool Transferred = false);

public sealed partial class NativeFranchiseMigration
{
    private static string StorylineJournal => Path.Combine(NativeLayoutState.Folder, "storyline-pending.json");
    private readonly Dictionary<string, (DateTime After, string Reason)> storylineRetry = new(StringComparer.Ordinal);
    private static string Work(Guid id) => Path.Combine(NativeLayoutState.Folder, "storyline-history", id.ToString("N"));
    private static string SeasonFolder(NativeSeason season) => Path.GetDirectoryName(season.Videos[0].TargetPath)!;

    private async Task<bool> UpdateStorylines(FranchiseCatalog catalog, string root, HashSet<string> scope,
        List<string> held, SyncPass pass, CancellationToken token)
    {
        var registry = state.Registry();
        foreach (var child in catalog.Franchises.Where(g => g.ParentFranchiseId is not null))
        {
            var parentId = child.ParentFranchiseId!;
            if (scope.Count > 0 && !scope.Contains(parentId)) continue;
            var before = registry.Groups.SingleOrDefault(g => g.Layout.FranchiseId == parentId);
            if (before?.Guide is null) continue;
            var members = child.Releases.Select(r => r.AniListId).ToHashSet();
            var moving = before.Layout.Seasons.Where(s => members.Contains(s.AniListId)).ToArray();
            if (moving.Length == 0) continue;
            var keep = before.Layout.Seasons.Except(moving).ToArray();
            try
            {
                if (pass.DeferredMaintenance.Contains(parentId) || PlayingSeries(before.Layout))
                {
                    if (pass.DeferredMaintenance.Add(parentId)) pass.DeferPlayback(before.Guide, "Storyline grouping");
                    pass.DeferredMaintenance.Add(child.FranchiseId);
                    continue;
                }
                if (storylineRetry.TryGetValue(child.FranchiseId, out var retry) && DateTime.UtcNow < retry.After)
                {
                    pass.Report(child, SyncProblem.Storyline);
                    held.Add(retry.Reason);
                    continue;
                }
                if (keep.Length == 0 || registry.Groups.Any(g => g.Layout.FranchiseId == child.FranchiseId)
                    || (before.Features ?? []).Any(f => members.Contains(f.ReleaseId)))
                    throw new InvalidOperationException("The active series cannot be divided without changing another entry or special feature.");
                var parent = catalog.Franchises.Single(g => g.FranchiseId == parentId);
                var siblings = catalog.Franchises.Where(g => g.FranchiseId == parentId || g.ParentFranchiseId == parentId)
                    .SelectMany(g => g.Releases).ToDictionary(r => r.AniListId);
                foreach (var season in before.Layout.Seasons)
                {
                    var original = before.Guide.Releases.Single(r => r.AniListId == season.AniListId);
                    if (!siblings.TryGetValue(season.AniListId, out var release) || release.Alias is null
                        || release.SourceProviderId is null || original.SourceProviderId != release.SourceProviderId
                        || Path.Combine(root, release.Alias) != season.SourceFolder)
                        throw new InvalidOperationException("The published release and its registered source do not agree.");
                }
                var target = Path.Combine(NativeLayoutState.LibraryPath, child.FranchiseId.Replace(':', '-'));
                if (Exists(target)) throw new InvalidOperationException("The storyline folder is already in use.");
                CheckWatchSources(before.Layout);
                var sourceSeries = RequireGroup(before.Layout);
                var indexed = VerifyNative(before.Layout, sourceSeries);
                var id = Guid.NewGuid();
                var stage = Path.Combine(Work(id), "staging");
                NativeLayout layout;
                try
                {
                    layout = NativeViewBuilder.StageStoryline(child, before.Layout, stage, target, sourceSeries, indexed);
                    File.WriteAllText(Path.Combine(stage, ".ryokan-storyline"), id.ToString("N"));
                }
                catch
                {
                    NativeLibraryPlan.RemoveStage(stage);
                    throw;
                }
                var change = new StorylineChange(id, registry.Revision, before, before with
                    { Layout = before.Layout with { Seasons = keep }, Guide = parent }, new NativeRegistration(layout, child));
                NativeLayoutState.WriteJson(StorylineJournal, change);
                try
                {
                    await ApplyStoryline(change, root, token).ConfigureAwait(false);
                }
                catch
                {
                    await RestoreStoryline().ConfigureAwait(false);
                    throw;
                }
                storylineRetry.Remove(child.FranchiseId);
                pass.Record(child, SyncAction.Storyline);
                return true;
            }
            catch (Exception error) when (!File.Exists(StorylineJournal)
                && error is InvalidOperationException or IOException or UnauthorizedAccessException)
            {
                var reason = $"{child.Title}: {error.Message}";
                storylineRetry[child.FranchiseId] = (DateTime.UtcNow + AutomaticFranchiseUpdates.CatchUpInterval, reason);
                pass.Report(child, SyncProblem.Storyline);
                held.Add(reason);
            }
        }
        return false;
    }

    private async Task ApplyStoryline(StorylineChange change, string sourceRoot, CancellationToken token)
    {
        var before = change.Before.Layout;
        var child = change.Child.Layout;
        var stage = Path.Combine(Work(change.Id), "staging");
        CheckPlayback(before);
        Directory.Move(stage, child.SeriesPath);
        await ScanLibrary(token).ConfigureAwait(false);
        var sourceSeries = RequireGroup(before);
        var newSeries = RequireGroup(child);
        var indexed = VerifyNative(before, sourceSeries);
        var newItems = VerifyNative(child, newSeries);
        var identities = new Dictionary<Guid, BaseItem>();
        foreach (var season in child.Seasons)
        {
            var previous = before.Seasons.Single(s => s.AniListId == season.AniListId && s.SourceSeasonId == season.SourceSeasonId);
            var sourceSeason = (Season)indexed[SeasonFolder(previous)];
            var newSeason = (Season)newItems[SeasonFolder(season)];
            identities.Add(sourceSeason.Id, newSeason);
            foreach (var viewer in users.GetUsers())
                if ((sourceSeries.IsVisible(viewer) && sourceSeason.IsVisible(viewer)) != (newSeries.IsVisible(viewer) && newSeason.IsVisible(viewer)))
                    throw new InvalidOperationException("A viewer would gain or lose access to this release.");
            var oldBySlot = previous.Videos.ToDictionary(video => video.Number);
            foreach (var video in season.Videos)
            {
                var old = oldBySlot[video.Number];
                if (video.End != old.End || video.SourceId != old.SourceId || video.SourcePath != old.SourcePath
                    || new FileInfo(video.TargetPath).LinkTarget != old.SourcePath || !File.Exists(video.TargetPath))
                    throw new InvalidOperationException("The two views point to different media.");
                var source = indexed[old.TargetPath];
                var target = newItems[video.TargetPath];
                foreach (var viewer in users.GetUsers())
                    if ((sourceSeries.IsVisible(viewer) && sourceSeason.IsVisible(viewer) && source.IsVisible(viewer))
                        != (newSeries.IsVisible(viewer) && newSeason.IsVisible(viewer) && target.IsVisible(viewer)))
                        throw new InvalidOperationException("A viewer would gain or lose access to an episode.");
                identities.Add(source.Id, target);
            }
        }
        var current = state.Registry();
        var published = FranchiseCatalog.Read(Path.Combine(sourceRoot, FranchiseCatalog.FileName));
        var settings = Plugin.Instance.Configuration;
        if (!settings.EnableAutomaticUpdates || settings.PreviewFranchiseIds is not { Length: 0 }
            || (settings.AutomaticFranchiseIds.Length > 0 && !settings.AutomaticFranchiseIds.Contains(before.FranchiseId)))
            throw new InvalidOperationException("The configured automatic update scope changed during the scan.");
        if (current.Revision != change.PreviousRevision || new[] { change.Child, change.Remaining }.Any(g =>
            !published.Franchises.Any(guide => guide.FranchiseId == g.Layout.FranchiseId && SameGuide(guide, g.Guide!))))
            throw new InvalidOperationException("The storyline changed during the scan.");
        CheckWatchSources(before);
        // Include an explicitly unplayed source: an old favorite or resume on
        // a previously used destination is a conflict even when the source is empty.
        CheckPlayback(before);
        CheckPlayback(child);
        var records = TransferSnapshot(identities, token, change.Id, new Dictionary<(Guid, Guid), UpdateUserItemDataDto>());
        NativeLayoutState.WriteJson(StorylineJournal, change with { Transferred = true });
        RequireIdle(identities.Keys.Concat(identities.Values.Select(item => item.Id)));
        foreach (var (live, archive) in RetiredSeasons(change))
        {
            CheckPlayback(before);
            CheckPlayback(child);
            MoveFile(live, archive, true);
        }
        state.SaveRegistry(new NativeRegistry(change.Id, current.Groups.Where(g => g.Layout.SeriesPath != before.SeriesPath)
            .Concat([change.Remaining, change.Child]).ToArray()));
        await ScanLibrary(token).ConfigureAwait(false);
        VerifyCutover(change.Remaining.Layout, child);
        VerifyProgress(records);
        File.Move(StorylineJournal, Path.Combine(Work(change.Id), "completed.json"));
        log.LogInformation("Split {Storyline} into its own series and verified {Episodes} playable files and {Count} playback records",
            child.Title, child.Seasons.Sum(s => s.Videos.Length), records.Length);
    }

    private static IEnumerable<(string Live, string Archive)> RetiredSeasons(StorylineChange change)
    {
        var remaining = change.Remaining.Layout.Seasons.Select(s => s.Number).ToHashSet();
        foreach (var season in change.Before.Layout.Seasons.Where(s => !remaining.Contains(s.Number)))
        {
            var path = SeasonFolder(season);
            if (Path.GetDirectoryName(path) != change.Before.Layout.SeriesPath || new DirectoryInfo(path).LinkTarget is not null)
                throw new InvalidDataException("The registered season is outside the generated series.");
            yield return (path, Path.Combine(Work(change.Id), "previous", Path.GetFileName(path)));
        }
    }

    private void CheckStorylineRollback(StorylineChange change, PlaybackRecord[] records)
    {
        var series = FindGroup(change.Child.Layout);
        if (series is null) return;
        var expected = records.ToDictionary(r => (r.UserId, r.NativeId));
        var items = library.GetItemList(new InternalItemsQuery { ParentId = series.Id, Recursive = true,
            IncludeItemTypes = [BaseItemKind.Episode, BaseItemKind.Season], IsVirtualItem = false }).Append(series);
        foreach (var item in items)
            foreach (var viewer in users.GetUsers())
            {
                var actual = Capture(userData.GetUserData(viewer, item));
                if (expected.TryGetValue((viewer.Id, item.Id), out var old) && EqualProgress(actual, old.Data)) continue;
                if (HasHistory(actual) || (change.Transferred && old is not null))
                    throw new InvalidOperationException("Both views are retained because playback changed during storyline recovery.");
            }
    }

    private async Task RestoreStoryline()
    {
        var change = FranchiseGuide.ReadJson<StorylineChange>(StorylineJournal, 64 * 1024 * 1024);
        var current = state.Registry();
        var before = change.Before.Layout;
        var child = change.Child.Layout;
        if ((current.Revision != change.Id && current.Revision != change.PreviousRevision)
            || !NativeViewBuilder.IsBelow(before.SeriesPath, NativeLayoutState.LibraryPath)
            || !NativeViewBuilder.IsBelow(child.SeriesPath, NativeLayoutState.LibraryPath)
            || before.SeriesPath == child.SeriesPath || change.Child.Guide?.ParentFranchiseId != before.FranchiseId)
            throw new InvalidOperationException("The pending storyline no longer matches the registered series.");
        CheckPlayback(before);
        CheckPlayback(child);
        var receipt = PlaybackPath(change.Id);
        var records = File.Exists(receipt) ? ReadReceipt(receipt) : [];
        CheckStorylineRollback(change, records);
        if (Directory.Exists(child.SeriesPath))
        {
            if (File.ReadAllText(Path.Combine(child.SeriesPath, ".ryokan-storyline")) != change.Id.ToString("N"))
                throw new InvalidOperationException("The destination is no longer the staged storyline.");
            CheckPlayback(before);
            CheckPlayback(child);
            Directory.Move(child.SeriesPath, Path.Combine(Work(change.Id), "staging"));
        }
        foreach (var (live, archive) in RetiredSeasons(change))
        {
            if (Directory.Exists(archive)) MoveFile(archive, live, true);
        }
        if (current.Revision == change.Id)
            state.SaveRegistry(new NativeRegistry(change.PreviousRevision, current.Groups.Where(g =>
                g.Layout.SeriesPath != before.SeriesPath && g.Layout.SeriesPath != child.SeriesPath).Append(change.Before).ToArray()));
        await ScanLibrary(CancellationToken.None).ConfigureAwait(false);
        VerifyNative(before);
        CheckPlayback(before);
        RestoreProgress(records);
        File.Delete(StorylineJournal);
        NativeLibraryPlan.RemoveStage(Path.Combine(Work(change.Id), "staging"));
    }
}
