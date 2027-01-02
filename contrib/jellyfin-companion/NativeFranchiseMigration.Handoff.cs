using System.Globalization;
using System.Xml;
using System.Xml.Linq;
using MediaBrowser.Controller.Entities.TV;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    internal string? CatalogRoot()
    {
        if (!File.Exists(CursorPath)) return null;
        var (_, _, locations) = Library();
        return locations.Contains(NativeLayoutState.LibraryPath, StringComparer.Ordinal)
            ? NativeLibraryPlan.FindSource(locations) : null;
    }

    // Ryokan atomically publishes its receipt before requesting RefreshLibrary.
    // The scan will prune a dangling episode *before* our usual completion event.
    // Keep the existing registration until Jellyfin can verify the new original:
    // Hides must let that original through this scan, even across a restart.
    internal void ProtectReplacements(bool attaching)
    {
        // Never wait on a migration that may itself be waiting for this scan.
        if (!operation.Wait(0))
        {
            if (attaching) RecheckAfterWrite();
            return;
        }
        try
        {
            var config = Plugin.Instance.Configuration;
            if (!config.EnableAutomaticUpdates || config.PreviewFranchiseIds.Length != 0
                || File.Exists(MaintenanceJournal) || File.Exists(StorylineJournal) || File.Exists(WatchChangePath)
                || File.Exists(NativeLibraryPlan.PlanPath) || CatalogRoot() is not { } root) return;

            var current = state.Registry();
            var catalog = FranchiseCatalog.Read(Path.Combine(root, FranchiseCatalog.FileName), current);
            if (catalog.RetirementRevision is not long revision || revision < 1
                || catalog.Retirements is not { Length: > 0 } events) return;
            var receipts = Receipts(events, revision);
            var cursors = Cursors();
            var scope = config.AutomaticFranchiseIds.ToHashSet(StringComparer.Ordinal);
            foreach (var group in current.Groups)
            {
                var layout = group.Layout;
                if (group.Guide is not { } guide || !InScope(guide, scope)
                    || !cursors.TryGetValue(layout.SeriesPath, out var cursor) || cursor.Revision >= revision)
                    continue;
                var relevant = RelevantReceipts(layout, receipts, cursor);
                if (relevant.Length == 0) continue;
                // The first pass writes its cursors before the watcher can attach.
                // A receipt in that window needs the indexed pass too, even when
                // a format change or removal cannot be protected by a link swap.
                if (attaching)
                {
                    RecheckAfterWrite();
                    attaching = false;
                }
                if (relevant.Any(r => r.Replacement is null)
                    || cursor.Inventory != Inventory(layout) || PlayingSeries(layout)) continue;
                try
                {
                    var change = PlanMaintenance(group, catalog, root, null, relevant, revision, cursor);
                    if (change is null) continue;
                    CheckLinks(change);
                    RecheckIntent(change, catalog, linksOnly: true);
                    if (SwapRetainedLinks(change))
                        log.LogInformation("Protected grouped playback before replacement indexing for {Title}", layout.Title);
                }
                catch (PlaybackWait) { /* The normal pass reports this wait. */ }
                catch (Exception error) when (error is InvalidOperationException or IOException or UnauthorizedAccessException
                    or XmlException or InvalidDataException)
                {
                    // The indexed pass owns holds, retries and all catalog writes.
                    log.LogDebug(error, "Waiting for indexed source verification for {Title}", layout.Title);
                }
            }
        }
        finally
        {
            operation.Release();
        }
    }

    private bool CanProtect(NativeSeason season, NativeVideo video, string path, int provider, Guid id)
    {
        if (video.Number <= 0 || (video.End ?? video.Number) != video.Number
            || Path.GetDirectoryName(video.SourcePath) != Path.GetDirectoryName(path)
            || Path.GetDirectoryName(path) != Path.Combine(season.SourceFolder, "Season 01")
            || new DirectoryInfo(Path.GetDirectoryName(path)!).LinkTarget is not null
            || new FileInfo(path).LinkTarget is not null
            || sessions.Sessions.Any(s => s.NowPlayingItem?.Id == id)
            || library.GetItemById(id) is not Episode episode || episode.Path != video.TargetPath
            || episode.ParentIndexNumber != season.Number || episode.IndexNumber != video.Number
            || (episode.IndexNumberEnd ?? video.Number) != video.Number
            || library.GetItemById(episode.ParentId) is not Season parent || !NativeViewBuilder.HasProvider(parent, provider))
            return false;

        return PublishedEpisode(season, video, path, provider);
    }

    private static bool PublishedEpisode(NativeSeason season, NativeVideo video, string path, int provider)
    {
        // NFO numbers are release-relative. A grouped season may have a
        // completely different number. Never infer the slot from a filename.
        if (!CheckEpisodeEvidence(path, video, provider, indexed: false)
            || ReadTitleFile(Path.Combine(season.SourceFolder, "tvshow.nfo")) is not { } show)
            return false;
        using var reader = XmlReader.Create(new StringReader(show), new XmlReaderSettings { DtdProcessing = DtdProcessing.Prohibit });
        var root = XDocument.Load(reader).Root;
        var key = provider > 0 ? "AniList" : "MyAnimeList";
        return root?.Name == "tvshow" && root.Elements("uniqueid")
                .Where(e => string.Equals((string?)e.Attribute("type"), key, StringComparison.OrdinalIgnoreCase))
                .ToArray() is [var unique]
            && unique.Value == Math.Abs((long)provider).ToString(CultureInfo.InvariantCulture);
    }

    private static bool CheckEpisodeEvidence(string path, NativeVideo video, int provider, bool indexed)
    {
        if (ReadTitleFile(Path.ChangeExtension(path, ".nfo")) is not { } text) return indexed;
        // Generic titles may lack the optional Ryokan marker. If present,
        // it must agree with the receipt even on the later indexed pass.
        const string marker = "<!-- Ryokan episode title";
        var first = text.IndexOf(marker, StringComparison.Ordinal);
        if (first < 0 && indexed) return true;
        try
        {
            return first < 0 ? EpisodeXml(text, 1, video.Number) is not null
                : first == text.LastIndexOf(marker, StringComparison.Ordinal)
                    && (video.End ?? video.Number) == video.Number
                    && PublishedTitleFromText(text, video.Number, value => value == provider) is not null;
        }
        catch (Exception error) when (error is XmlException or InvalidOperationException)
        {
            return false;
        }
    }

    private bool SwapRetainedLinks(SourceChange change)
    {
        var switched = false;
        var originals = change.Before.Layout.Seasons.SelectMany(s => s.Videos)
            .ToDictionary(v => Path.ChangeExtension(v.TargetPath, null), StringComparer.Ordinal);
        foreach (var target in change.Retire)
        {
            if (!change.Install.TryGetValue(target, out var source)) continue;
            if (new FileInfo(target).LinkTarget == source) continue;
            // External tracks use the same generated stem as their video.
            var name = Path.GetFileName(target);
            var stem = Path.Combine(Path.GetDirectoryName(target)!, name[..name.IndexOf('.')]);
            var video = originals[stem];
            var prior = target == video.TargetPath ? video.SourcePath
                : Path.ChangeExtension(video.SourcePath, target[stem.Length..]);
            // Publish one filesystem rename in the same directory. A crash
            // leaves either the original or the verified link, never a hole.
            var stage = target + "." + Guid.NewGuid().ToString("N") + ".tmp";
            File.CreateSymbolicLink(stage, source);
            try
            {
                if (new FileInfo(target).LinkTarget != prior || Exists(video.SourcePath)
                    || new FileInfo(source).LinkTarget is not null || !File.Exists(source))
                    throw new IOException("The registered link or replacement changed during handoff.");
                CheckPlayback(change);
                File.Move(stage, target, overwrite: true);
                switched = true;
            }
            finally
            {
                File.Delete(stage);
            }
        }
        return switched;
    }
}
