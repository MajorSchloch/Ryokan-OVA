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
    private DateTime nextTitleCheck;

    // A guide can stay identical while an episode title arrives days later.
    // Read sidecars only for indexed placeholders, never during a page request.
    private async Task RefreshEpisodeTitles(Guid libraryId, string root, Series[] sources,
        HashSet<string> scope, SyncPass pass, CancellationToken token)
    {
        // Playback stops and scan completions can arrive in bursts. The
        // ordinary 15-minute inventory pass also checks for late titles.
        if (DateTime.UtcNow < nextTitleCheck) return;
        var registered = state.Registry().Groups;
        var owners = registered.SelectMany(group => group.Layout.Seasons
            .SelectMany(season => season.Videos.Select(video => (group, season, video))))
            .ToLookup(item => item.video.TargetPath, StringComparer.Ordinal);
        var originals = sources.ToLookup(series => series.Id);
        var indexed = library.GetItemList(new InternalItemsQuery
        {
            ParentId = libraryId,
            Recursive = true,
            CollapseBoxSetItems = false,
            GroupByPresentationUniqueKey = false,
            IncludeItemTypes = [BaseItemKind.Episode]
        }).OfType<Episode>();
        var updated = 0;
        foreach (var episode in indexed)
        {
            token.ThrowIfCancellationRequested();
            if (episode.IndexNumber is not int n || n <= 0 || (episode.IndexNumberEnd ?? n) != n
                || episode.Name != $"Episode {n}" || episode.IsLocked || episode.LockedFields.Contains(MetadataField.Name)
                || string.IsNullOrEmpty(episode.Path)) continue;
            try
            {
                string? title;
                if (NativeViewBuilder.IsBelow(episode.Path, NativeLayoutState.LibraryPath))
                {
                    if (owners[episode.Path].ToArray() is not [var owner]) continue;
                    var (group, season, video) = owner;
                    if (group.Guide is not { } guide || season.IsSpecials || video.SpecialAniListId.HasValue
                        || (scope.Count > 0 && !scope.Contains(guide.FranchiseId)
                            && !(guide.ParentFranchiseId is { } parent && scope.Contains(parent)))
                        || pass.DeferredMaintenance.Contains(guide.FranchiseId)
                        || pass.Findings.Keys.Any(key => key.Id == guide.FranchiseId)
                        || season.Number != episode.ParentIndexNumber || video.Number != n || (video.End ?? n) != n
                        || !NativeViewBuilder.IsBelow(video.SourcePath, season.SourceFolder)
                        || !NativeViewBuilder.IsBelow(season.SourceFolder, root)
                        || !NativeViewBuilder.IsBelow(video.TargetPath, group.Layout.SeriesPath)
                        || new FileInfo(video.TargetPath).LinkTarget != video.SourcePath
                        || guide.Releases.SingleOrDefault(r => r.AniListId == season.AniListId) is not
                            { SourceProviderId: int provider, Alias: { } alias } release
                        || Path.Combine(root, alias) != season.SourceFolder
                        || release.Format is ReleaseFormat.Movie or ReleaseFormat.Special || release.Episodes == 1
                        || library.GetItemById(episode.ParentId) is not Season parentSeason
                        || parentSeason.Path != Path.GetDirectoryName(video.TargetPath)
                        || !NativeViewBuilder.HasProvider(parentSeason, provider)) continue;
                    title = PublishedTitle(video.SourcePath, n, id => id == provider);
                    if (title is null || !UpdateGeneratedTitle(episode, title)) continue;
                }
                else
                {
                    // A standalone release has no native registration. Require the exact
                    // indexed series and the signed provider ID in Ryokan's title marker.
                    if (scope.Count != 0 || episode.ParentIndexNumber != 1
                        || originals[episode.SeriesId].ToArray() is not [var source]
                        || !NativeViewBuilder.IsBelow(episode.Path, source.Path)
                        || registered.Any(g => g.Layout.Seasons.Any(s => s.SourceFolder == source.Path))) continue;
                    title = PublishedTitle(episode.Path, n, id => NativeViewBuilder.HasProvider(source, id));
                    if (title is null) continue;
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
            }
            catch (Exception error) when (error is IOException or UnauthorizedAccessException or XmlException
                or InvalidDataException or InvalidOperationException or ArgumentException)
            {
                log.LogWarning(error, "Could not apply a late episode title for {Episode}. Will retry.", episode.Id);
            }
        }
        nextTitleCheck = DateTime.UtcNow.AddMinutes(5);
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
