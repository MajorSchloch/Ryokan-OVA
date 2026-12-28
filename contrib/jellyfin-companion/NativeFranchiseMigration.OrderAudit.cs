using System.Xml;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Model.Entities;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    private int orderCheckRequested = 1;
    private DateTime nextOrderCheck;

    internal void RequestOrderCheck() => Interlocked.Exchange(ref orderCheckRequested, 1);

    private static bool ReadyForOrderCheck(FranchiseGuide guide, HashSet<string> scope, SyncPass pass) =>
        InScope(guide, scope) && !pass.DeferredMaintenance.Contains(guide.FranchiseId)
        && !pass.Findings.Keys.Any(key => key.Id == guide.FranchiseId);

    // Check the coordinates Jellyfin actually indexed. Stable IDs alone miss
    // metadata refreshes that put an episode on the wrong side of a boundary.
    // Play All, Next Up and the guide all use these same registered slots.
    private async Task AuditEpisodeOrder(Episode[] snapshot, string root, FranchiseCatalog catalog,
        Dictionary<string, SourceCursor> cursors, HashSet<string> scope, SyncPass pass, CancellationToken token)
    {
        var episodes = snapshot.Where(e => !string.IsNullOrEmpty(e.Path))
            .ToLookup(e => Path.GetDirectoryName(Path.GetDirectoryName(e.Path)), StringComparer.Ordinal);

        foreach (var group in state.Presentation().Values)
        {
            token.ThrowIfCancellationRequested();
            var layout = group.Layout;
            if (group.Guide is not { } guide || !InScope(guide, scope)) continue;
            if (!ReadyForOrderCheck(guide, scope, pass) || !cursors.TryGetValue(layout.SeriesPath, out var cursor)
                || cursor.Revision != catalog.RetirementRevision
                || catalog.Franchises.FirstOrDefault(g => g.FranchiseId == guide.FranchiseId) is not { } published)
            {
                RequestOrderCheck();
                continue;
            }
            try
            {
                var indexed = episodes[layout.SeriesPath].ToArray();
                var remaining = indexed.ToDictionary(e => e.Path, StringComparer.Ordinal);
                var corrections = new List<(NativeSeason Season, NativeVideo Video, Episode Item)>();
                foreach (var season in layout.Seasons)
                {
                    if (group.Features?.Any(f => f.ReleaseId == season.AniListId) == true) continue;
                    foreach (var video in season.Videos)
                    {
                        if (!remaining.Remove(video.TargetPath, out var item) || item.PrimaryVersionId.HasValue
                            || cursor.Episodes.GetValueOrDefault(video.TargetPath) != item.Id)
                            throw new InvalidOperationException("The episode index changed during verification.");
                        if (item.ParentIndexNumber != season.Number || item.IndexNumber != video.Number
                            || (item.IndexNumberEnd ?? item.IndexNumber) != (video.End ?? video.Number))
                            corrections.Add((season, video, item));
                    }
                }
                if (remaining.Count != 0) throw new InvalidOperationException("Unregistered episodes in the grouped series.");
                if (corrections.Count > 0)
                {
                    if (DeferOrderChange(layout, guide, pass)) continue;
                    if (cursor.Inventory != Inventory(layout) || corrections.Any(c =>
                        !CanRestoreSlot(root, catalog, group, c.Season, c.Video, c.Item, indexed)))
                        throw new InvalidOperationException("Could not confirm an unlocked, uncontested episode slot.");
                    foreach (var (season, video, item) in corrections)
                    {
                        token.ThrowIfCancellationRequested();
                        // The original inventory may predate another edit. Never
                        // write a stale object or overwrite a later lock.
                        if (DeferOrderChange(layout, guide, pass)) break;
                        if (library.GetItemById(item.Id) is not Episode fresh || fresh.Path != video.TargetPath
                            || fresh.ParentId != item.ParentId || fresh.PrimaryVersionId.HasValue
                            || Coordinates(fresh) != Coordinates(item)
                            || !CanRestoreSlot(root, catalog, group, season, video, fresh, indexed))
                            throw new InvalidOperationException("The episode changed during verification.");
                        await RestoreSlot(fresh, season, video, token).ConfigureAwait(false);
                        pass.Record(guide, SyncAction.Position);
                        indexed[Array.IndexOf(indexed, item)] = fresh;
                    }
                    if (!ReadyForOrderCheck(guide, scope, pass)) continue;
                }
                // Validate the same projection used by the native endpoints.
                // A missing file creates a gap in the route, not a bad mapping.
                if (NativePlaybackRoute.Eligible(group) && SameGuide(published, guide)
                    && NativePlaybackRoute.Resolve(group, state.Availability.Read(group), indexed, _ => default, checkFiles: false) is null)
                    throw new InvalidOperationException("The indexed episodes do not map uniquely to the published route.");
            }
            catch (Exception error) when (error is InvalidOperationException or ArgumentException or IOException
                or UnauthorizedAccessException or XmlException or InvalidDataException or KeyNotFoundException)
            {
                RequestOrderCheck();
                pass.Report(guide, SyncProblem.WatchOrder);
                log.LogWarning(error, "Will recheck native watch order for {Franchise}", guide.FranchiseId);
            }
        }
        nextOrderCheck = DateTime.UtcNow + AutomaticFranchiseUpdates.CatchUpInterval;
    }

    private bool DeferOrderChange(NativeLayout layout, FranchiseGuide guide, SyncPass pass)
    {
        var scanning = ScanRunning();
        if (!scanning && !PlayingSeries(layout)) return false;
        RequestOrderCheck();
        if (scanning) pass.Report(guide, SyncProblem.Indexing);
        else pass.DeferPlayback(guide, "Episode order");
        return true;
    }

    // Both positions must be uncontested. Moving out of a shared slot
    // can otherwise reassign history associated with its episode number.
    private static bool Overlaps(Episode other, int? season, int? start, int? end) =>
        other.ParentIndexNumber == season && other.IndexNumber <= (end ?? start)
        && (other.IndexNumberEnd ?? other.IndexNumber) >= start;

    private bool CanRestoreSlot(string root, FranchiseCatalog catalog, NativeRegistration group, NativeSeason season,
        NativeVideo video, Episode item, Episode[] indexed)
    {
        // The layout is the authority for native slots. The two NFOs are
        // independent evidence. Never infer a slot from a filename or title.
        var layout = group.Layout;
        var target = SeasonFolder(season);
        if (season.IsSpecials || video.SpecialAniListId.HasValue || video.Number <= 0
            || (video.End ?? video.Number) != video.Number || item.IsLocked || item.LockedFields.Length != 0
            || indexed.Any(other => other.Id != item.Id && (Overlaps(other, season.Number, video.Number, video.End)
                || Overlaps(other, item.ParentIndexNumber, item.IndexNumber, item.IndexNumberEnd))))
            return false;

        if (group.Guide!.Releases.Single(r => r.AniListId == season.AniListId) is not
                { SourceProviderId: int provider, Alias: { } alias } release || video.Number > release.Episodes
            || catalog.Franchises.SelectMany(g => g.Releases.Where(r => r.SourceProviderId == provider
                || string.Equals(r.Alias, alias, StringComparison.OrdinalIgnoreCase))
                .Select(r => (g.FranchiseId, Release: r))).ToArray() is not [var owner]
            || owner.FranchiseId != group.Guide.FranchiseId || owner.Release.AniListId != season.AniListId
            || owner.Release.SourceProviderId != provider || owner.Release.Alias != alias || video.Number > owner.Release.Episodes
            || Path.Combine(root, alias) != season.SourceFolder)
            return false;

        if (Path.GetFullPath(video.TargetPath) != video.TargetPath
            || Path.GetDirectoryName(video.SourcePath) != Path.Combine(season.SourceFolder, "Season 01")
            || new DirectoryInfo(Path.GetDirectoryName(video.SourcePath)!).LinkTarget is not null
            || new FileInfo(video.SourcePath).LinkTarget is not null || !EpisodeAvailability.Playable(video)
            || Path.GetDirectoryName(layout.SeriesPath) != NativeLayoutState.LibraryPath
            || Path.GetDirectoryName(target) != layout.SeriesPath || Path.GetDirectoryName(video.TargetPath) != target
            || new DirectoryInfo(NativeLayoutState.LibraryPath).LinkTarget is not null
            || new DirectoryInfo(layout.SeriesPath).LinkTarget is not null || new DirectoryInfo(target).LinkTarget is not null)
            return false;

        if (library.GetItemById(item.SeriesId) is not Series series || series.IsLocked
            || Path.TrimEndingDirectorySeparator(series.Path) != layout.SeriesPath
            || series.GetProviderId("RyokanFranchise") != layout.FranchiseId
            || !PresentationRegistry.IndexMatches(group, series.Id, library)
            || library.GetItemById(item.ParentId) is not Season parent || parent.IsLocked || parent.ParentId != series.Id
            || parent.IndexNumber != season.Number || Path.TrimEndingDirectorySeparator(parent.Path) != target
            || !NativeViewBuilder.HasProvider(parent, provider))
            return false;
        return ReadTitleFile(Path.ChangeExtension(item.Path, ".nfo")) is { } text
            && EpisodeXml(text, season.Number, video.Number) is not null
            && PublishedEpisode(season, video, video.SourcePath, provider);
    }

    private static (int?, int?, int?) Coordinates(Episode item) =>
        (item.ParentIndexNumber, item.IndexNumber, item.IndexNumberEnd);

    private async Task RestoreSlot(Episode item, NativeSeason season, NativeVideo video, CancellationToken token)
    {
        var before = Coordinates(item);
        try
        {
            (item.ParentIndexNumber, item.IndexNumber, item.IndexNumberEnd) = (season.Number, video.Number, video.End);
            await item.UpdateToRepositoryAsync(ItemUpdateType.MetadataEdit, token).ConfigureAwait(false);
        }
        catch
        {
            (item.ParentIndexNumber, item.IndexNumber, item.IndexNumberEnd) = before;
            throw;
        }
        log.LogInformation("Restored native episode position for {Episode}", item.Id);
    }
}
