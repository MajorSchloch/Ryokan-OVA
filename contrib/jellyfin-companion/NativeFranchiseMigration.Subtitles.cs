namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    // Same-path replacements have no retirement receipt. Once the regular
    // inventory check agrees with the current guide, diff only the subtitle
    // links. This also repairs a restart between publication and the scan.
    private void RefreshSubtitles(NativeRegistration group, SourceCursor cursor, FranchiseCatalog catalog, SyncPass pass, CancellationToken token)
    {
        static HashSet<string> Tracks(string directory) => Directory.EnumerateFiles(directory)
            .Where(file => NativeViewBuilder.SubtitleExtensions.Contains(Path.GetExtension(file))).ToHashSet(StringComparer.Ordinal);

        var layout = group.Layout;
        foreach (var season in layout.Seasons.Where(s => !s.IsSpecials && s.Videos.Length > 0))
        {
            token.ThrowIfCancellationRequested();
            if (group.Features?.Any(f => f.ReleaseId == season.AniListId) == true) continue;
            var source = Path.Combine(season.SourceFolder, "Season 01");
            var target = SeasonFolder(season);
            if (new DirectoryInfo(source).LinkTarget is not null || new DirectoryInfo(target).LinkTarget is not null
                || !Directory.Exists(source) || !Directory.Exists(target)) continue;
            var originals = Tracks(source);
            var grouped = Tracks(target);
            if (originals.Count == 0 && grouped.Count == 0) continue;
            foreach (var video in season.Videos)
            {
                if (Path.GetDirectoryName(video.SourcePath) != source || Path.GetDirectoryName(video.TargetPath) != target) continue;
                var name = Path.GetFileNameWithoutExtension(video.SourcePath);
                var stem = Path.GetFileNameWithoutExtension(video.TargetPath);
                var add = NativeViewBuilder.Companions(video.SourcePath, target, stem, originals)
                    .Where(link => !grouped.Contains(link.Target) && !Exists(link.Target)).ToArray();
                // Reverse the same mapping. A custom file or a link into any
                // other location never belongs to this repair.
                var stale = NativeViewBuilder.Companions(video.TargetPath, source, name, grouped)
                    .Where(link => !originals.Contains(link.Target) && new FileInfo(link.Source).LinkTarget == link.Target).ToArray();
                if (add.Length == 0 && stale.Length == 0) continue;
                if (PlayingSeries(layout))
                {
                    pass.DeferPlayback(group.Guide!, "Subtitle links");
                    return;
                }

                // A title containing dots can itself be another video's prefix.
                if (season.Videos.Where(other => other != video).Select(other => Path.GetFileNameWithoutExtension(other.SourcePath))
                    .Any(other => other == name || name.StartsWith(other + ".", StringComparison.Ordinal)
                        || other.StartsWith(name + ".", StringComparison.Ordinal))) continue;
                if (group.Guide!.Releases.Single(r => r.AniListId == season.AniListId) is not
                        { SourceProviderId: int provider, Alias: { } alias }
                    || catalog.Franchises.SelectMany(g => g.Releases).Count(r => r.SourceProviderId == provider
                        || string.Equals(r.Alias, alias, StringComparison.OrdinalIgnoreCase)) != 1
                    || cursor.Inventory != Inventory(layout) || ScanRunning()
                    || !CompleteRelease(season.SourceFolder, layout.Seasons.Where(s => s.SourceFolder == season.SourceFolder).ToArray())
                    || !ConfirmedEpisode(layout, season, video, cursor, provider)) continue;

                var changed = false;
                foreach (var (file, link) in add)
                {
                    if (new FileInfo(file) is not { Exists: true, LinkTarget: null, Length: > 0 })
                        throw new IOException("An external subtitle changed during import.");
                    File.CreateSymbolicLink(link, file);
                    changed = true;
                }
                foreach (var (link, file) in stale)
                {
                    // A missing directory or denied read is not proof of removal.
                    try { File.GetAttributes(file); }
                    catch (FileNotFoundException)
                    {
                        if (new FileInfo(link).LinkTarget != file) continue;
                        File.Delete(link);
                        changed = true;
                    }
                }
                if (changed)
                {
                    monitor.ReportFileSystemChanged(video.TargetPath);
                    pass.Record(group.Guide!, SyncAction.Subtitles);
                }
            }
        }
    }
}
