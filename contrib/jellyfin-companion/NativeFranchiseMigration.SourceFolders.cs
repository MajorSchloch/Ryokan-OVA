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
