using Jellyfin.Data.Enums;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    // Only the automatic worker touches this state. Directory timestamps work
    // through the export's intermediate symlinks, unlike a recursive watcher
    // on the catalog root. A timestamp is a hint, never a new mapping.
    private readonly Dictionary<string, DateTime> folderTimes = new(StringComparer.Ordinal);
    private readonly HashSet<string> changedFolders = new(StringComparer.Ordinal);
    private string[] watchedFolders = [];
    private int folderOffset;
    private bool retryFolderCheck;

    // A folder timestamp can reflect a same-path encode or a subtitle
    // change. Only narrow the pass after proving that every touched group
    // still has its exact source inventory. Additions, removals, track
    // journals and ambiguous ownership use the normal reconciliation path.
    private bool TryCheckFolders(Guid libraryId, NativeRegistry registry, FranchiseCatalog catalog, string root,
        HashSet<string> scope, Lazy<ILookup<string, Series>> indexed, Dictionary<string, SourceCursor> cursors,
        SyncPass pass, CancellationToken token)
    {
        if (changedFolders.Count == 0 || pendingTracks.Count != 0 || catalog.RetirementRevision is null or < 0
            || Volatile.Read(ref orderCheckRequested) != 0 || DateTime.UtcNow >= nextOrderCheck
            || DateTime.UtcNow >= nextEpisodeCheck || !Health.IsCaughtUp()) return false;

        var remaining = new HashSet<string>(changedFolders, StringComparer.Ordinal);
        var affected = new List<(NativeRegistration Group, SourceCursor Cursor)>();
        foreach (var group in registry.Groups)
        {
            token.ThrowIfCancellationRequested();
            var layout = group.Layout;
            var folders = layout.Seasons.SelectMany(s => s.Videos)
                .Select(v => Path.GetDirectoryName(v.SourcePath)!).Where(changedFolders.Contains)
                .Distinct(StringComparer.Ordinal).ToArray();
            if (folders.Length == 0) continue;
            if (folders.Any(folder => !remaining.Remove(folder) || !NativeViewBuilder.IsBelow(folder, root))
                || group.Guide is not { } guide || !InScope(guide, scope)
                || !cursors.TryGetValue(layout.SeriesPath, out var cursor) || cursor.Episodes.Count == 0
                || cursor.Revision != catalog.RetirementRevision || cursor.Inventory != Inventory(layout)
                || !catalog.Franchises.Any(g => g.FranchiseId == guide.FranchiseId && SameGuide(g, guide))) return false;
            affected.Add((group, cursor));
        }
        if (remaining.Count != 0 || ScanRunning()) return false;
        try
        {
            // Apply the usual source, link and index checks, limited to
            // the affected registrations. Never query with an empty ID set.
            var ids = new Lazy<HashSet<Guid>>(() => library.GetItemIds(new InternalItemsQuery
            {
                AncestorIds = [libraryId], IsVirtualItem = false,
                GroupByPresentationUniqueKey = false, CollapseBoxSetItems = false,
                IncludeItemTypes = [BaseItemKind.Episode],
                ItemIds = affected.SelectMany(a => a.Cursor.Episodes.Values).Distinct().ToArray()
            }).ToHashSet());
            foreach (var (group, _) in affected)
                if (CheckAvailability(group.Guide!, group, root, indexed, cursors, ids, out _) != Availability.Current)
                    return false;
            foreach (var (group, cursor) in affected)
                RefreshSubtitles(group, cursor, catalog, pass, token);
        }
        catch (Exception error) when (error is InvalidOperationException or IOException or UnauthorizedAccessException)
        {
            // The full pass isolates and reports failures per franchise.
            return false;
        }
        pass.FoldersOnly = true;
        return true;
    }

    private void TrackSourceFolders(NativeRegistration[] groups, string root, HashSet<string> scope, CancellationToken token)
    {
        var current = groups.Where(g => g.Guide is { } guide && InScope(guide, scope))
            .SelectMany(g => g.Layout.Seasons)
            .Where(s => NativeViewBuilder.IsBelow(s.SourceFolder, root))
            .SelectMany(s => s.Videos.Where(v => NativeViewBuilder.IsBelow(v.SourcePath, s.SourceFolder)))
            .Select(v => Path.GetDirectoryName(v.SourcePath)!).ToHashSet(StringComparer.Ordinal);
        foreach (var removed in watchedFolders.Where(path => !current.Contains(path))) folderTimes.Remove(removed);
        changedFolders.IntersectWith(current);
        watchedFolders = [.. current];
        SourceFoldersChanged(token);
    }

    internal bool SourceFoldersChanged(CancellationToken token)
    {
        if (!Plugin.Instance.Configuration.EnableAutomaticUpdates) return false;
        // The operation lock can be busy on the only tick that sees a swap.
        // Scans and players have their own completion notifications.
        var changed = retryFolderCheck;
        var count = Math.Min(256, watchedFolders.Length);
        for (var i = 0; i < count; i++)
        {
            token.ThrowIfCancellationRequested();
            if (folderOffset >= watchedFolders.Length) folderOffset = 0;
            var folder = watchedFolders[folderOffset++];
            try
            {
                var info = new DirectoryInfo(folder);
                if (!info.Exists) continue;
                var time = info.LastWriteTimeUtc;
                if (folderTimes.TryGetValue(folder, out var previous) && previous != time)
                {
                    changedFolders.Add(folder);
                    changed = true;
                }
                folderTimes[folder] = time;
            }
            catch (Exception e) when (e is IOException or UnauthorizedAccessException or ArgumentException)
            {
                // A missing mount is not a deletion. Keep the last good timestamp.
            }
        }
        return changed;
    }
}
