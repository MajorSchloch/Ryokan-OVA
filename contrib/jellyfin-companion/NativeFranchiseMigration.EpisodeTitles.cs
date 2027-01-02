using System.Globalization;
using System.Text;
using System.Xml;
using System.Xml.Linq;
using Jellyfin.Data.Enums;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Model.Entities;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    private DateTime nextEpisodeCheck;

    // A guide can stay identical while an episode title arrives days later.
    // Read title and artwork sidecars during catch-up, never during a page request.
    private async Task RefreshEpisodeDetails(Guid libraryId, string root, Lazy<Series[]> sources,
        HashSet<string> scope, Dictionary<string, SourceCursor> cursors, SyncPass pass, CancellationToken token,
        Episode[]? inventory = null)
    {
        // Playback stops and scan completions can arrive in bursts. The
        // ordinary 15-minute inventory pass also checks for late titles.
        var registered = state.Registry().Groups;
        if (!pass.FoldersOnly) TrackSourceFolders(registered, root, scope, token);
        var due = !pass.FoldersOnly && DateTime.UtcNow >= nextEpisodeCheck;
        if (!due && changedFolders.Count == 0) return;
        var owners = registered.SelectMany(group => group.Layout.Seasons
            .SelectMany(season => season.Videos.Select(video => (group, season, video))))
            .ToLookup(item => item.video.TargetPath, StringComparer.Ordinal);
        var originals = new Lazy<ILookup<Guid, Series>>(() => sources.Value.ToLookup(series => series.Id));
        var indexed = due ? inventory ?? library.GetItemList(new InternalItemsQuery
        {
            AncestorIds = [libraryId],
            IsVirtualItem = false,
            CollapseBoxSetItems = false,
            GroupByPresentationUniqueKey = false,
            IncludeItemTypes = [BaseItemKind.Episode]
        }).OfType<Episode>() : owners.Where(items => items.Count() == 1)
            .Select(items => items.First())
            .Where(item => changedFolders.Contains(Path.GetDirectoryName(item.video.SourcePath)!))
            .Select(item => cursors.GetValueOrDefault(item.group.Layout.SeriesPath)?.Episodes.GetValueOrDefault(item.video.TargetPath))
            .OfType<Guid>().Where(id => id != Guid.Empty).Distinct()
            .Select(id => library.GetItemById(id)).OfType<Episode>();
        var updated = 0;
        var deferred = false;
        foreach (var item in indexed)
        {
            token.ThrowIfCancellationRequested();
            var episode = item;
            if (episode.IndexNumber is not int n || n <= 0 || episode.IsLocked || string.IsNullOrEmpty(episode.Path)) continue;
            var placeholder = due && (episode.IndexNumberEnd ?? n) == n && episode.Name == $"Episode {n}"
                && !episode.LockedFields.Contains(MetadataField.Name);
            try
            {
                // An audit can precede a manual edit. Never persist an old
                // episode object over a new title, lock or series label.
                if (placeholder && inventory is not null)
                {
                    if (library.GetItemById(item.Id) is not Episode current || current.IsLocked
                        || current.LockedFields.Contains(MetadataField.Name) || current.Name != $"Episode {n}"
                        || current.Path != item.Path || current.SeriesId != item.SeriesId || current.ParentId != item.ParentId
                        || current.IndexNumber != n || current.IndexNumberEnd != item.IndexNumberEnd
                        || current.ParentIndexNumber != item.ParentIndexNumber) continue;
                    episode = current;
                }
                string? title;
                string ownerId, ownerName;
                if (NativeViewBuilder.IsBelow(episode.Path, NativeLayoutState.LibraryPath))
                {
                    if (owners[episode.Path].ToArray() is not [var owner]) continue;
                    var (group, season, video) = owner;
                    if (group.Guide is not { } guide || !InScope(guide, scope)
                        || pass.DeferredMaintenance.Contains(guide.FranchiseId)
                        || pass.Findings.Keys.Any(key => key.Id == guide.FranchiseId)
                        || season.Number != episode.ParentIndexNumber || video.Number != n || (video.End ?? n) != (episode.IndexNumberEnd ?? n)
                        || !NativeViewBuilder.IsBelow(video.SourcePath, season.SourceFolder)
                        || !NativeViewBuilder.IsBelow(season.SourceFolder, root)
                        || !NativeViewBuilder.IsBelow(video.TargetPath, group.Layout.SeriesPath)
                        || new FileInfo(video.TargetPath).LinkTarget != video.SourcePath
                        || guide.Releases.SingleOrDefault(r => r.AniListId == season.AniListId) is not
                            { SourceProviderId: int provider, Alias: { } alias } release
                        || Path.Combine(root, alias) != season.SourceFolder) continue;
                    var sourceInfo = new FileInfo(video.SourcePath);
                    var changed = episode.Size is > 0 && sourceInfo.Exists && sourceInfo.LinkTarget is null
                        && sourceInfo.Length > 0 && (sourceInfo.Length != episode.Size
                            || (episode.DateModified != default && sourceInfo.LastWriteTimeUtc - episode.DateModified > TimeSpan.FromSeconds(1))
                            // A staged file can carry an older source timestamp.
                            || (pendingTracks.TryGetValue(episode.Path, out var handoff)
                                && sourceInfo.LastWriteTimeUtc == handoff.Modified && sourceInfo.Length == handoff.Bytes
                                && DifferentTime(episode.DateModified, handoff.Modified) && MatchesStage(sourceInfo, handoff)))
                        && cursors.TryGetValue(group.Layout.SeriesPath, out var cursor)
                        && cursor.Episodes.GetValueOrDefault(episode.Path) == episode.Id;
                    var thumb = due && !changed && FranchiseArtwork.NeedsThumbnail(episode) && sourceInfo.Exists
                        && sourceInfo.LinkTarget is null && sourceInfo.Length > 0
                        && cursors.TryGetValue(group.Layout.SeriesPath, out var saved)
                        && saved.Episodes.GetValueOrDefault(episode.Path) == episode.Id
                        ? FranchiseArtwork.Thumbnail(video) : null;
                    if ((!changed && !placeholder && thumb is null) || library.GetItemById(episode.ParentId) is not Season parentSeason
                        || parentSeason.Path != Path.GetDirectoryName(video.TargetPath)
                        || !NativeViewBuilder.HasProvider(parentSeason, provider)) continue;
                    // A same-path upgrade changes neither the guide nor the link.
                    // Ask Jellyfin to probe the exact grouped item on its own queue.
                    title = placeholder && !season.IsSpecials && !video.SpecialAniListId.HasValue
                        && release.Format is not (ReleaseFormat.Movie or ReleaseFormat.Special) && release.Episodes != 1
                        ? PublishedTitle(video.SourcePath, n, id => id == provider) : null;
                    if (!changed && title is null && thumb is null) continue;
                    if (PlayingSeries(group.Layout) || ScanRunning())
                    {
                        deferred = true;
                        if (ScanRunning()) pass.Report(guide, SyncProblem.Indexing);
                        else pass.DeferPlayback(guide, "Episode details");
                        continue;
                    }
                    if (changed) monitor.ReportFileSystemChanged(episode.Path);
                    if (thumb is not null && !parentSeason.IsLocked && !season.IsSpecials
                        && library.GetItemById(episode.SeriesId) is Series { IsLocked: false } series
                        && series.Path == group.Layout.SeriesPath && parentSeason.ParentId == series.Id
                        && CheckEpisodeEvidence(video.SourcePath, video, provider, indexed: true)
                        && library.GetItemById(episode.Id) is Episode fresh && fresh.Path == episode.Path
                        && await FranchiseArtwork.FillThumbnail(fresh, thumb, token).ConfigureAwait(false))
                    {
                        episode.ImageInfos = fresh.ImageInfos;
                        pass.Record(guide, SyncAction.Artwork);
                    }
                    if (title is null || !UpdateGeneratedTitle(episode, title)) continue;
                    ownerId = guide.FranchiseId;
                    ownerName = guide.Title;
                }
                else
                {
                    // A standalone release has no native registration. Require the exact
                    // indexed series and the signed provider ID in Ryokan's title marker.
                    if (!placeholder || scope.Count != 0 || episode.ParentIndexNumber != 1
                        || originals.Value[episode.SeriesId].ToArray() is not [var source]
                        || !NativeViewBuilder.IsBelow(episode.Path, source.Path)
                        || registered.Any(g => g.Layout.Seasons.Any(s => s.SourceFolder == source.Path))) continue;
                    title = PublishedTitle(episode.Path, n, id => NativeViewBuilder.HasProvider(source, id));
                    if (title is null) continue;
                    ownerId = source.Id.ToString("N");
                    ownerName = source.Name;
                    if (PlayingItems().Any(i => i.Id == episode.Id || NativeViewBuilder.IsBelow(i.Path, source.Path)))
                    {
                        deferred = true;
                        pass.DeferPlayback(ownerId, ownerName, "Episode details");
                        continue;
                    }
                }

                // Preserve the item and all viewer data. Do not fetch other metadata or artwork.
                var old = episode.Name;
                episode.Name = title;
                try
                {
                    await episode.UpdateToRepositoryAsync(ItemUpdateType.MetadataEdit, token).ConfigureAwait(false);
                }
                catch
                {
                    episode.Name = old;
                    throw;
                }
                updated++;
                pass.Record(ownerId, ownerName, SyncAction.Title);
            }
            catch (Exception error) when (error is IOException or UnauthorizedAccessException or XmlException
                or InvalidDataException or InvalidOperationException or ArgumentException)
            {
                log.LogWarning(error, "Could not refresh episode details for {Episode}. Will retry.", episode.Id);
            }
        }
        // Other steps can defer a group before its title lookup above.
        changedFolders.Clear();
        if (deferred || pass.Findings.Keys.Any(key => key.Problem == SyncProblem.Playback)) nextEpisodeCheck = default;
        else if (due) nextEpisodeCheck = DateTime.UtcNow.AddMinutes(5);
        if (updated > 0) log.LogInformation("Updated {Count} placeholder episode titles", updated);
    }

    private static string? ReadTitleFile(string path)
    {
        var info = new FileInfo(path);
        if (!info.Exists || info.LinkTarget is not null || info.Length is 0 or > 65536) return null;
        return File.ReadAllText(path);
    }

    private static XElement? EpisodeXml(string text, int season, int episode)
    {
        using var reader = XmlReader.Create(new StringReader(text), new XmlReaderSettings
        {
            DtdProcessing = DtdProcessing.Prohibit,
            MaxCharactersInDocument = 65536
        });
        var root = XDocument.Load(reader).Root;
        if (root?.Name != "episodedetails" || root.Elements("title").SingleOrDefault() is not { HasElements: false }
            || root.Elements("episode").SingleOrDefault()?.Value != episode.ToString(CultureInfo.InvariantCulture)
            || root.Elements("season").SingleOrDefault()?.Value != season.ToString(CultureInfo.InvariantCulture)
            || root.Elements().Any(e => e.Name.LocalName.ToLowerInvariant() is "episodenumberend" or "lockdata" or "lockedfields"))
            return null;
        return root;
    }

    private static string? PublishedTitle(string path, int number, Func<int, bool> matches)
    {
        if (!File.Exists(path) || ReadTitleFile(Path.ChangeExtension(path, ".nfo")) is not { } text) return null;
        return PublishedTitleFromText(text, number, matches);
    }

    private static string? PublishedTitleFromText(string text, int number, Func<int, bool> matches)
    {
        using var lines = new StringReader(text);
        if (lines.ReadLine() is not "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>"
            || lines.ReadLine()?.Split(' ') is not ["<!--", "Ryokan", "episode", "title", var provider, var slot, "-->"]
            || !int.TryParse(provider, NumberStyles.AllowLeadingSign, CultureInfo.InvariantCulture, out var id)
            || id == 0 || !matches(id) || slot != number.ToString(CultureInfo.InvariantCulture)) return null;
        var title = EpisodeXml(text, 1, number)?.Element("title")?.Value.Trim();
        return string.IsNullOrEmpty(title) || title.Length > 1024 || title == $"Episode {number}" ? null : title;
    }

    // Only the generated view is writable. Preserve every other byte of the
    // generated NFO and support a retry between replacing it and saving the item.
    private static bool UpdateGeneratedTitle(Episode episode, string title)
    {
        var path = Path.ChangeExtension(episode.Path, ".nfo");
        if (ReadTitleFile(path) is not { } text || episode.ParentIndexNumber is not int season
            || episode.IndexNumber is not int n || EpisodeXml(text, season, n) is not { } xml) return false;
        var existing = xml.Element("title")!.Value;
        if (existing == title) return true;
        return existing == episode.Name && ReplaceGeneratedTitle(path, text, existing, title);
    }

    private static bool ReplaceGeneratedTitle(string path, string text, string old, string title)
    {
        var prior = new XElement("title", old).ToString(SaveOptions.DisableFormatting);
        var replacement = new XElement("title", title).ToString(SaveOptions.DisableFormatting);
        var position = text.IndexOf(prior, StringComparison.Ordinal);
        if (position < 0 || position != text.LastIndexOf(prior, StringComparison.Ordinal)) return false;
        var changed = text[..position] + replacement + text[(position + prior.Length)..];
        return ReplaceGeneratedFile(path, text, changed);
    }

    private static bool ReplaceGeneratedFile(string path, string text, string changed)
    {
        if (changed.Length > 65536 || Encoding.UTF8.GetByteCount(changed) > 65533) return false;
        var temporary = path + "." + Guid.NewGuid().ToString("N") + ".tmp";
        try
        {
            File.WriteAllText(temporary, changed, Encoding.UTF8);
            if (ReadTitleFile(path) != text) return false;
            File.Move(temporary, path, overwrite: true);
            return true;
        }
        finally
        {
            File.Delete(temporary);
        }
    }
}
