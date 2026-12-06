using System.Globalization;
using System.Text.Json;
using System.Xml.Linq;
using Emby.Naming.Common;
using Jellyfin.Data.Enums;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Controller.Resolvers;
using MediaBrowser.Model.IO;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

internal sealed record NativeVideo(Guid SourceId, string SourcePath, string TargetPath, int Number, int? End);
internal sealed record NativeSeason(int AniListId, int Number, string Title, string SourceFolder, Guid? SourceSeasonId, NativeVideo[] Videos);
internal sealed record NativeLayout(string FranchiseId, string LibraryName, string Title, string SeriesPath, NativeSeason[] Seasons);

public sealed class NativeLayoutState(ILogger<NativeLayoutState> log)
{
    private readonly object sync = new();
    private Dictionary<string, NativeSeason>? hidden;
    internal static string Folder => Path.Combine(Plugin.Instance.DataFolderPath, "native-franchise");
    internal static string LibraryPath => Path.Combine(Folder, "library");
    internal static string LayoutPath => Path.Combine(Folder, "layout.json");
    internal static string ActivePath => Path.Combine(Folder, "active");

    internal static NativeLayout? Read() => File.Exists(LayoutPath)
        ? JsonSerializer.Deserialize<NativeLayout>(File.ReadAllText(LayoutPath))
          ?? throw new InvalidDataException("The native franchise layout is empty.")
        : null;

    internal bool IsActive => File.Exists(ActivePath);

    internal void SetActive(NativeLayout layout, bool active)
    {
        lock (sync)
        {
            if (active)
            {
                File.WriteAllText(ActivePath + ".tmp", layout.FranchiseId);
                File.Move(ActivePath + ".tmp", ActivePath, true);
            }
            else
            {
                File.Delete(ActivePath);
            }

            hidden = active ? SourceFolders(layout) : [];
        }
    }

    internal bool Hides(string path)
    {
        NativeSeason? season;
        lock (sync)
        {
            hidden ??= ReadActiveSources();
            hidden.TryGetValue(path, out season);
        }

        return season is not null && NativeViewBuilder.StillCoversSource(season);
    }

    private Dictionary<string, NativeSeason> ReadActiveSources()
    {
        try
        {
            return IsActive && Read() is { } layout ? SourceFolders(layout) : [];
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or JsonException or ArgumentException)
        {
            log.LogWarning(error, "The native franchise layout is unreadable. Original releases will be scanned.");
            return [];
        }
    }

    private static Dictionary<string, NativeSeason> SourceFolders(NativeLayout layout) =>
        layout.Seasons.ToDictionary(season => season.SourceFolder, StringComparer.Ordinal);
}

public sealed class NativeFranchiseIgnoreRule(NativeLayoutState state) : IResolverIgnoreRule
{
    public bool ShouldIgnore(FileSystemMetadata fileInfo, BaseItem? parent) =>
        fileInfo.IsDirectory && state.Hides(fileInfo.FullName);
}

internal static class NativeViewBuilder
{
    private static readonly HashSet<string> VideoExtensions = new(new NamingOptions().VideoFileExtensions, StringComparer.OrdinalIgnoreCase);
    private static readonly HashSet<string> CompanionExtensions = new(StringComparer.OrdinalIgnoreCase)
    {
        ".srt", ".ass", ".ssa", ".vtt", ".sup", ".sub", ".idx", ".smi",
        ".mka", ".aac", ".ac3", ".eac3", ".flac", ".mp3", ".opus", ".wav"
    };

    internal static NativeLayout Build(FranchiseGuide guide, string libraryName, Guid libraryId, ILibraryManager library)
    {
        if (Directory.Exists(NativeLayoutState.Folder))
        {
            throw new InvalidOperationException("An existing native franchise directory has no layout.");
        }

        var candidates = library.GetItemList(new InternalItemsQuery
        {
            ParentId = libraryId,
            Recursive = true,
            CollapseBoxSetItems = false,
            IncludeItemTypes = [BaseItemKind.Series]
        });
        var title = PathSegment(guide.Title);
        var finalSeries = Path.Combine(NativeLayoutState.LibraryPath, title);
        Directory.CreateDirectory(Path.GetDirectoryName(NativeLayoutState.Folder)!);
        var stage = Path.Combine(Path.GetDirectoryName(NativeLayoutState.Folder)!, ".native-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(stage);
        try
        {
            var series = Directory.CreateDirectory(Path.Combine(stage, "library", title)).FullName;
            var owner = candidates.OfType<Series>().SingleOrDefault(item => $"anilist:{AniListId(item)}" == guide.FranchiseId);
            WriteNfo(Path.Combine(series, "tvshow.nfo"), new XElement("tvshow",
                new XElement("title", guide.Title), new XElement("plot", owner?.Overview),
                owner?.Genres.Select(genre => new XElement("genre", genre)),
                new XElement("uniqueid", new XAttribute("type", "RyokanFranchise"), guide.FranchiseId)));
            if (owner is not null)
            {
                LinkPoster(owner.Path, series);
            }

            var seasons = new List<NativeSeason>();
            var slot = 0;
            foreach (var release in guide.Releases)
            {
                slot++;
                var sources = candidates.OfType<Series>().Where(item => AniListId(item) == release.AniListId).ToArray();
                if (sources.Length == 0)
                {
                    continue;
                }
                if (sources.Length != 1)
                {
                    throw new InvalidOperationException($"AniList {release.AniListId} has several matching releases in this library.");
                }

                var source = sources[0];
                var query = library.GetItemList(new InternalItemsQuery
                {
                    ParentId = source.Id,
                    Recursive = true,
                    IncludeItemTypes = [BaseItemKind.Season, BaseItemKind.Episode],
                    IsVirtualItem = false
                });
                var episodes = query.OfType<Episode>().Where(item => !string.IsNullOrEmpty(item.Path)).ToArray();
                if (episodes.Length == 0)
                {
                    continue;
                }

                var sourceSeasons = query.OfType<Season>().ToArray();
                if (sourceSeasons.Length != 1 || episodes.Any(item =>
                    item.IndexNumber is null or <= 0 || item.ParentIndexNumber != sourceSeasons[0].IndexNumber
                    || !IsBelow(item.Path, source.Path) || !File.Exists(item.Path)))
                {
                    throw new InvalidOperationException($"AniList {release.AniListId} has an unresolved season or video.");
                }

                var seasonName = "Season " + slot.ToString("00", CultureInfo.InvariantCulture);
                var seasonPath = Directory.CreateDirectory(Path.Combine(series, seasonName)).FullName;
                WriteNfo(Path.Combine(seasonPath, "season.nfo"), new XElement("season",
                    new XElement("title", release.Title), new XElement("seasonnumber", slot),
                    new XElement("plot", source.Overview),
                    ContentTags(source),
                    new XElement("uniqueid", new XAttribute("type", "AniList"), release.AniListId)));

                LinkPoster(sourceSeasons[0].Path, seasonPath);
                if (owner is null && seasons.Count == 0)
                {
                    LinkPoster(source.Path, series);
                }

                var numbers = new HashSet<int>();
                var paths = new HashSet<string>(StringComparer.Ordinal);
                var videos = new List<NativeVideo>();
                foreach (var episode in episodes.OrderBy(item => item.IndexNumber))
                {
                    var first = episode.IndexNumber!.Value;
                    var end = episode.IndexNumberEnd;
                    var last = end ?? first;
                    if (last < first || last - first > 100 || !paths.Add(episode.Path)
                        || Enumerable.Range(first, last - first + 1).Any(number => !numbers.Add(number)))
                    {
                        throw new InvalidOperationException($"AniList {release.AniListId} has overlapping or alternate video entries.");
                    }

                    var stem = $"S{slot:00}E{first:00}";
                    if (last > first)
                    {
                        stem += $"E{last:00}";
                    }

                    var name = stem + Path.GetExtension(episode.Path);
                    File.CreateSymbolicLink(Path.Combine(seasonPath, name), episode.Path);
                    LinkCompanions(episode.Path, seasonPath, stem);
                    WriteNfo(Path.Combine(seasonPath, stem + ".nfo"), new XElement("episodedetails",
                        new XElement("title", episode.Name), new XElement("season", slot),
                        new XElement("episode", first), new XElement("plot", episode.Overview),
                        last > first ? new XElement("episodenumberend", last) : null,
                        ContentTags(episode, source),
                        episode.PremiereDate is DateTime date ? new XElement("aired", date.ToString("yyyy-MM-dd", CultureInfo.InvariantCulture)) : null));
                    videos.Add(new NativeVideo(episode.Id, episode.Path, Path.Combine(finalSeries, seasonName, name), first, end));
                }

                seasons.Add(new NativeSeason(release.AniListId, slot, release.Title, source.Path, sourceSeasons[0].Id, videos.ToArray()));
            }

            if (seasons.Count == 0)
            {
                throw new InvalidOperationException("No guide releases have playable videos in the configured Anime library.");
            }

            var layout = new NativeLayout(guide.FranchiseId, libraryName, guide.Title, finalSeries, seasons.ToArray());
            File.WriteAllText(Path.Combine(stage, "layout.json"), JsonSerializer.Serialize(layout));
            Directory.Move(stage, NativeLayoutState.Folder);
            return layout;
        }
        finally
        {
            if (Directory.Exists(stage))
            {
                Directory.Delete(stage, true);
            }
        }
    }

    private static int AniListId(BaseItem item)
    {
        var values = item.ProviderIds.Where(pair => pair.Key.Equals("AniList", StringComparison.OrdinalIgnoreCase))
            .Select(pair => pair.Value).Distinct().ToArray();
        return values.Length == 1 && int.TryParse(values[0], NumberStyles.None, CultureInfo.InvariantCulture, out var id)
            ? id
            : 0;
    }

    internal static bool StillCoversSource(NativeSeason season)
    {
        try
        {
            var files = Directory.EnumerateFiles(season.SourceFolder, "*", new EnumerationOptions
            {
                RecurseSubdirectories = true,
                AttributesToSkip = 0
            });
            var videos = files.Where(file => VideoExtensions.Contains(Path.GetExtension(file))).ToHashSet(StringComparer.Ordinal);
            return videos.SetEquals(season.Videos.Select(video => video.SourcePath))
                && season.Videos.All(video => File.Exists(video.TargetPath) && new FileInfo(video.TargetPath).LinkTarget == video.SourcePath);
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            return false;
        }
    }

    internal static bool IsBelow(string? path, string root) =>
        !string.IsNullOrWhiteSpace(path) && !string.IsNullOrWhiteSpace(root) && Path.IsPathFullyQualified(path)
        && Path.GetFullPath(path).StartsWith(Path.TrimEndingDirectorySeparator(Path.GetFullPath(root)) + Path.DirectorySeparatorChar, StringComparison.Ordinal);

    private static string PathSegment(string name)
    {
        var value = new string(name.Select(c => c is '/' or '\\' or ':' || char.IsControl(c) ? '-' : c).ToArray()).Trim();
        if (value is "" or "." or ".." || value.Length > 170)
        {
            throw new InvalidDataException("A franchise or release title is not usable as a native path.");
        }

        return value;
    }

    private static IEnumerable<XElement> ContentTags(BaseItem item, BaseItem? parent = null)
    {
        var rating = item.OfficialRating ?? parent?.OfficialRating;
        if (!string.IsNullOrEmpty(rating))
        {
            yield return new XElement("mpaa", rating);
        }

        var customRating = item.CustomRating ?? parent?.CustomRating;
        if (!string.IsNullOrEmpty(customRating))
        {
            yield return new XElement("customrating", customRating);
        }

        foreach (var tag in item.Tags.Concat(parent?.Tags ?? []).Distinct(StringComparer.OrdinalIgnoreCase))
        {
            yield return new XElement("tag", tag);
        }
    }

    private static void WriteNfo(string path, XElement root) => new XDocument(root).Save(path);

    private static void LinkPoster(string source, string destination)
    {
        if (string.IsNullOrEmpty(source) || !Directory.Exists(source))
        {
            return;
        }

        var poster = new[] { "folder.jpg", "poster.jpg", "folder.png", "poster.png" }
            .Select(name => Path.Combine(source, name)).FirstOrDefault(File.Exists);
        if (poster is not null)
        {
            File.CreateSymbolicLink(Path.Combine(destination, "folder" + Path.GetExtension(poster)), poster);
        }
    }

    private static void LinkCompanions(string source, string destination, string targetStem)
    {
        var sourceStem = Path.GetFileNameWithoutExtension(source);
        foreach (var sibling in Directory.EnumerateFiles(Path.GetDirectoryName(source)!))
        {
            var name = Path.GetFileName(sibling);
            if (name.StartsWith(sourceStem + ".", StringComparison.Ordinal)
                && CompanionExtensions.Contains(Path.GetExtension(name)))
            {
                File.CreateSymbolicLink(Path.Combine(destination, targetStem + name[sourceStem.Length..]), sibling);
            }
        }
    }
}
