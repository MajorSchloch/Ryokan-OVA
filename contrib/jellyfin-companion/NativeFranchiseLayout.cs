using System.Globalization;
using System.Text.Json;
using System.Text.Json.Serialization;
using System.Xml.Linq;
using Emby.Naming.Common;
using Jellyfin.Data.Enums;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Controller.Resolvers;
using MediaBrowser.Model.Entities;
using MediaBrowser.Model.IO;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

internal sealed record NativeVideo(Guid SourceId, string SourcePath, string TargetPath, int Number, int? End,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] int? SpecialAniListId = null);
internal sealed record NativeSeason(int AniListId, int Number, string Title, string SourceFolder, Guid? SourceSeasonId, NativeVideo[] Videos,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingDefault)] bool IsSpecials = false);
internal sealed record NativeLayout(string FranchiseId, string LibraryName, string Title, string SeriesPath, NativeSeason[] Seasons);

internal sealed record NativeRegistration(NativeLayout Layout, FranchiseGuide? Guide,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] NativeFeature[]? Features = null,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] string? CorrectedTitle = null,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] GapFill[]? GapFills = null);
internal sealed record NativeRegistry(Guid Revision, NativeRegistration[] Groups);

public sealed class NativeLayoutState(ILogger<NativeLayoutState> log)
{
    internal readonly EpisodeAvailabilityCache Availability = new();

    private readonly object sync = new();
    private NativeRegistry? catalog;
    private IReadOnlyDictionary<string, NativeRegistration>? presentation;
    private Dictionary<string, NativeSeason[]>? hidden;
    private Dictionary<string, NativeFeature>? featureSeasons;
    internal static string Folder => Path.Combine(Plugin.Instance.DataFolderPath, "native-franchise");
    internal static string LibraryPath => Path.Combine(Folder, "library");
    internal static string LayoutPath => Path.Combine(Folder, "layout.json");
    internal static string ActivePath => Path.Combine(Folder, "active");
    internal static string PreviewPath => Path.Combine(Folder, "preview");
    private static string CatalogPath => Path.Combine(Folder, "library-groups.json");

    internal static NativeLayout? Read() => File.Exists(LayoutPath)
        ? JsonSerializer.Deserialize<NativeLayout>(File.ReadAllText(LayoutPath))
          ?? throw new InvalidDataException("The native franchise layout is empty.")
        : null;

    internal bool IsActive => File.Exists(ActivePath);

    internal NativeRegistry Registry()
    {
        lock (sync)
        {
            return catalog ??= LoadRegistry();
        }
    }

    internal IReadOnlyDictionary<string, NativeRegistration> Presentation()
    {
        lock (sync)
        {
            return presentation ??= PresentationRegistry.Build(Registry());
        }
    }

    private NativeRegistry LoadRegistry()
    {
        if (File.Exists(CatalogPath))
        {
            return FranchiseGuide.ReadJson<NativeRegistry>(CatalogPath, 32 * 1024 * 1024);
        }

        var pilot = IsActive ? Read() : null;
        return new NativeRegistry(Guid.Empty, pilot is null ? [] : [new NativeRegistration(pilot, null)]);
    }

    internal NativeRegistration? Find(string path) =>
        Registry().Groups.SingleOrDefault(entry => entry.Layout.SeriesPath == path);

    internal void SaveRegistry(NativeRegistry registry)
    {
        lock (sync)
        {
            WriteJson(CatalogPath, registry);
            catalog = registry;
            presentation = null;
            hidden = null;
            featureSeasons = null;
        }
    }

    internal static void WriteJson<T>(string path, T value, JsonSerializerOptions? options = null)
    {
        var pending = path + ".tmp";
        using (var stream = File.Create(pending))
        {
            if (!OperatingSystem.IsWindows())
            {
                File.SetUnixFileMode(pending, UnixFileMode.UserRead | UnixFileMode.UserWrite);
            }
            JsonSerializer.Serialize(stream, value, options ?? FranchiseGuide.JsonOptions);
            stream.Flush(flushToDisk: true);
        }
        File.Move(pending, path, true);
    }

    internal void SetActive(bool active)
    {
        lock (sync)
        {
            if (active)
            {
                File.WriteAllText(ActivePath + ".tmp", Read()!.FranchiseId);
                File.Move(ActivePath + ".tmp", ActivePath, true);
            }
            else
            {
                File.Delete(ActivePath);
            }

            catalog = null;
            presentation = null;
            hidden = null;
            featureSeasons = null;
        }
    }

    internal bool Hides(string path)
    {
        NativeSeason[]? seasons;
        lock (sync)
        {
            hidden ??= ReadActiveSources();
            featureSeasons ??= [];
            if (featureSeasons.TryGetValue(path, out var feature))
                return File.Exists(feature.ExtraPath) && new FileInfo(feature.ExtraPath).LinkTarget == feature.EpisodePath
                    && NativeViewBuilder.SourceVideos(path).SetEquals([feature.EpisodePath]);
            hidden.TryGetValue(path, out seasons);
        }

        return seasons is not null && NativeViewBuilder.StillCoversSource(path, seasons);
    }

    private Dictionary<string, NativeSeason[]> ReadActiveSources()
    {
        try
        {
            var groups = Registry().Groups;
            featureSeasons = groups.SelectMany(group => group.Features ?? [])
                .ToDictionary(feature => Path.GetDirectoryName(feature.EpisodePath)!, StringComparer.Ordinal);
            return groups
                .SelectMany(group => group.Layout.Seasons.GroupBy(season => season.SourceFolder, StringComparer.Ordinal))
                .ToDictionary(seasons => seasons.Key, seasons => seasons.ToArray(), StringComparer.Ordinal);
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or JsonException or ArgumentException)
        {
            log.LogWarning(error, "The native franchise layout is unreadable. Original releases will be scanned.");
            featureSeasons = [];
            return [];
        }
    }
}

public sealed class NativeFranchiseIgnoreRule(NativeLayoutState state) : IResolverIgnoreRule
{
    public bool ShouldIgnore(FileSystemMetadata fileInfo, BaseItem? parent) =>
        fileInfo.IsDirectory && state.Hides(fileInfo.FullName);
}

internal static class NativeViewBuilder
{
    private static readonly HashSet<string> VideoExtensions = new(new NamingOptions().VideoFileExtensions, StringComparer.OrdinalIgnoreCase);
    internal static readonly HashSet<string> SubtitleExtensions = new(StringComparer.OrdinalIgnoreCase)
    {
        ".srt", ".ass", ".ssa", ".vtt", ".sup", ".sub", ".idx", ".smi"
    };
    internal static readonly HashSet<string> CompanionExtensions = new(SubtitleExtensions, StringComparer.OrdinalIgnoreCase)
    {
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
            var layout = BuildGroup(guide, libraryName, finalSeries, Path.Combine(stage, "library", title),
                candidates.OfType<Series>().ToArray(), library, null, null)
                ?? throw new InvalidOperationException("No guide releases have playable videos in the configured Anime library.");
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

    internal static NativeLayout? BuildGroup(
        FranchiseGuide guide, string libraryName, string finalSeries, string stage,
        IReadOnlyList<Series> candidates, ILibraryManager library, string? sourceRoot, NativeLayout? previous)
    {
        var legacy = sourceRoot is null;
        var title = previous?.Title ?? guide.Title;
        var seasons = (previous?.Seasons ?? []).OrderBy(season => season.Number).ToList();
        var existing = seasons.ToLookup(season => season.AniListId);
        var reserved = legacy ? [] : NativeFranchiseMigration.RetiredSlots(finalSeries);
        var slot = Math.Max(seasons.LastOrDefault()?.Number ?? 0, reserved.Keys.DefaultIfEmpty().Max());
        var claimed = seasons.Select(season => season.SourceFolder).ToHashSet(StringComparer.Ordinal);
        var sources = guide.Releases.ToDictionary(release => release.AniListId, release =>
        {
            var provider = release.SourceProviderId ?? release.AniListId;
            if (!legacy && (release.Alias is null || release.SourceProviderId is null))
            {
                return null;
            }
            var folder = legacy ? null : Path.Combine(sourceRoot!, release.Alias!);
            // Count only folders with videos when choosing the initial slots.
            // Empty follow folders may or may not have a Jellyfin series yet.
            if (folder is not null && !claimed.Contains(folder)
                && (!Directory.Exists(folder) || !VideoPaths(folder).Any()))
                return null;
            var matches = candidates.Where(item => (folder is null || item.Path == folder) && HasProvider(item, provider)).ToArray();
            if (matches.Length > 1)
            {
                throw new InvalidOperationException($"Provider ID {provider} matches several releases in this library.");
            }

            if (matches.Length == 0 && folder is not null && !claimed.Contains(folder))
            {
                throw new InvalidOperationException($"The indexed release does not match provider ID {provider}.");
            }
            return matches.SingleOrDefault();
        });

        // A series that starts at S2 should also be S2 for clients which
        // display only the native slot. Never renumber an existing season.
        var numberedStart = !legacy && guide.ParentFranchiseId is null
            && (previous is null ? sources.Values.Count(s => s is not null) == 1 : seasons.All(s => s.Number > 1));
        foreach (var release in guide.Releases)
        {
            if (sources[release.AniListId] is not { } source)
            {
                continue;
            }

            var oldSeasons = existing[release.AniListId].ToArray();
            if (oldSeasons.Length == 0 && !claimed.Add(source.Path))
            {
                throw new InvalidOperationException("Two releases claim the same original folder.");
            }
            if (oldSeasons.Any(season => season.SourceFolder != source.Path))
            {
                throw new InvalidOperationException("An active release changed its original folder.");
            }

            var children = library.GetItemList(new InternalItemsQuery
            {
                ParentId = source.Id,
                Recursive = true,
                IncludeItemTypes = [BaseItemKind.Season, BaseItemKind.Episode],
                IsVirtualItem = false
            });
            var episodes = children.OfType<Episode>().Where(item => !string.IsNullOrEmpty(item.Path)).ToArray();
            if (episodes.Length == 0)
            {
                if (!legacy && oldSeasons.Length == 0)
                    throw new InvalidOperationException("The original release videos have not been indexed yet.");
                continue;
            }

            var episodesBySeason = episodes.ToLookup(episode => episode.ParentIndexNumber);
            var sourceSeasons = children.OfType<Season>().Where(season => episodesBySeason.Contains(season.IndexNumber))
                .OrderBy(season => season.IndexNumber == 0).ToArray();
            var preferredSlot = numberedStart && oldSeasons.Length == 0
                ? guide.SeasonSlot(release, allowBase: previous is not null) : null;
            // A release can have one regular season and an accompanying Season 0.
            if (sourceSeasons.Length is 0 or > 2
                || (preferredSlot.HasValue && sourceSeasons[0].IndexNumber is null or <= 0)
                || (sourceSeasons.Length == 2 && (sourceSeasons[0].IndexNumber is null or <= 0 || sourceSeasons[1].IndexNumber != 0))
                || episodes.Any(item => item.IndexNumber is null or <= 0 || !IsBelow(item.Path, source.Path) || !File.Exists(item.Path)
                    || sourceSeasons.All(season => season.IndexNumber != item.ParentIndexNumber)))
            {
                throw new InvalidOperationException($"Provider ID {release.AniListId} has an unresolved season or video.");
            }

            if (oldSeasons.Any(old => sourceSeasons.All(season => season.Id != old.SourceSeasonId)))
            {
                throw new InvalidOperationException("An active release changed its original season.");
            }

            var declared = episodes.Select(episode => episode.Path).ToHashSet(StringComparer.Ordinal);
            if (declared.Count != episodes.Length || !SourceVideos(source.Path).SetEquals(declared))
            {
                throw new InvalidOperationException("The indexed videos do not cover the original release folder.");
            }

            foreach (var sourceSeason in sourceSeasons)
            {
                var oldSeason = oldSeasons.SingleOrDefault(season => season.SourceSeasonId == sourceSeason.Id);
                var specials = sourceSeasons.Length == 2 && sourceSeason.IndexNumber == 0;
                if (oldSeason is not null)
                {
                    if (oldSeason.IsSpecials != specials)
                    {
                        throw new InvalidOperationException("An active release changed the role of an original season.");
                    }
                    seasons.Remove(oldSeason);
                }
                var number = oldSeason?.Number ?? slot + 1;
                if (!specials && oldSeason is null && reserved.FirstOrDefault(r => r.Value == release.AniListId).Key is > 0 and var restored
                    && seasons.All(s => s.Number != restored))
                    number = restored;
                else if (!specials && preferredSlot is int candidate && !reserved.ContainsKey(candidate) && seasons.All(s => s.Number != candidate))
                    number = candidate;
                slot = Math.Max(slot, number);
                var seasonTitle = oldSeason?.Title ?? (specials ? $"{release.Title} (Specials)" : legacy ? release.Title : SeasonTitle(release));
                seasons.Add(BuildSeason(release, source, sourceSeason, episodesBySeason[sourceSeason.IndexNumber], oldSeason,
                    finalSeries, stage, number, seasonTitle, specials));
            }
        }

        var regular = seasons.Where(season => !season.IsSpecials).ToArray();
        if (regular.Length == 0 || (!legacy && previous is null && regular is [var only] && !guide.CanStartWith(only.AniListId)))
        {
            return null;
        }
        if (previous is null)
        {
            var sourceId = legacy ? guide.Owner : guide.MetadataSeason(regular)?.AniListId;
            var owner = sourceId.HasValue ? sources.GetValueOrDefault(sourceId.Value) : null;
            var metadata = !legacy && owner is not null && sourceId is int id
                ? FranchiseMetadata.Read(guide, id, owner.Path) : null;
            if (guide.MetadataReleaseIds is not null && metadata is null && !legacy) owner = null;
            var series = new XElement("tvshow",
                new XElement("title", title), new XElement("plot", owner?.Overview),
                owner?.Genres.Select(genre => new XElement("genre", genre)),
                new XElement("uniqueid", new XAttribute("type", "RyokanFranchise"), guide.FranchiseId));
            if (legacy) CopyPoster(owner, stage);
            else if (owner is not null && metadata is not null)
            {
                metadata.Apply(series);
                FranchiseArtwork.Supply(stage, owner.Path, owner);
            }
            WriteNfo(Path.Combine(stage, "tvshow.nfo"), series);
        }

        return new NativeLayout(previous?.FranchiseId ?? guide.FranchiseId, libraryName, title, finalSeries,
            seasons.OrderBy(season => season.Number).ToArray());
    }

    private static NativeSeason BuildSeason(GuideRelease release, Series source, Season sourceSeason, IEnumerable<Episode> episodes,
        NativeSeason? previous, string finalSeries, string stage, int number, string title, bool specials,
        IReadOnlyDictionary<string, NativeVideo>? relocating = null)
    {
        var seasonName = "Season " + number.ToString("00", CultureInfo.InvariantCulture);
        var seasonPath = Path.Combine(stage, seasonName);
        var priorVideos = previous?.Videos.ToDictionary(video => video.Number) ?? [];
        var numbers = new HashSet<int>();
        var videos = new List<NativeVideo>();
        foreach (var episode in episodes.OrderBy(item => item.IndexNumber))
        {
            var first = episode.IndexNumber!.Value;
            var end = episode.IndexNumberEnd;
            var last = end ?? first;
            var specialId = specials ? SpecialReleaseId(episode, release) : null;
            if (last < first || last - first > 100 || Enumerable.Range(first, last - first + 1).Any(index => !numbers.Add(index)))
            {
                throw new InvalidOperationException($"Provider ID {release.AniListId} has overlapping or alternate videos.");
            }
            if (priorVideos.Remove(first, out var prior))
            {
                if (prior.SourcePath != episode.Path || prior.End != end)
                {
                    throw new InvalidOperationException("An active episode changed its source path or episode range.");
                }
                if (specialId.HasValue && prior.SpecialAniListId.HasValue && specialId != prior.SpecialAniListId)
                    throw new InvalidOperationException("An attached special changed its release identity.");
                videos.Add(prior with { SpecialAniListId = specialId ?? prior.SpecialAniListId });
                continue;
            }

            Directory.CreateDirectory(seasonPath);
            var stem = $"S{number:00}E{first:00}";
            if (last > first)
            {
                stem += $"E{last:00}";
            }

            var name = stem + Path.GetExtension(episode.Path);
            var original = relocating is null ? null : relocating[episode.Path];
            var sourcePath = original?.SourcePath ?? episode.Path;
            File.CreateSymbolicLink(Path.Combine(seasonPath, name), sourcePath);
            LinkCompanions(sourcePath, seasonPath, stem);
            WriteNfo(Path.Combine(seasonPath, stem + ".nfo"), new XElement("episodedetails",
                new XElement("title", episode.Name), new XElement("season", number),
                new XElement("episode", first), new XElement("plot", episode.Overview),
                last > first ? new XElement("episodenumberend", last) : null,
                ContentTags(episode, source),
                episode.PremiereDate is DateTime date ? new XElement("aired", date.ToString("yyyy-MM-dd", CultureInfo.InvariantCulture)) : null));
            videos.Add(new NativeVideo(original?.SourceId ?? episode.Id, sourcePath, Path.Combine(finalSeries, seasonName, name), first, end, original?.SpecialAniListId ?? specialId));
        }

        if (priorVideos.Count != 0)
        {
            throw new InvalidOperationException("An active season lost an original episode.");
        }
        if (previous is null)
        {
            var provider = release.SourceProviderId ?? release.AniListId;
            WriteNfo(Path.Combine(seasonPath, "season.nfo"), new XElement("season",
                new XElement("title", title), new XElement("seasonnumber", number),
                new XElement("plot", relocating is null ? source.Overview : sourceSeason.Overview),
                relocating is null ? ContentTags(source) : ContentTags(sourceSeason, source),
                new XElement("uniqueid", new XAttribute("type", provider > 0 ? "AniList" : "MyAnimeList"), Math.Abs((long)provider))));
            CopyPoster(sourceSeason, seasonPath);
        }

        return new NativeSeason(release.AniListId, number, title, source.Path, sourceSeason.Id, videos.ToArray(), specials);
    }

    internal static NativeLayout StageStoryline(FranchiseGuide guide, NativeLayout old, string stage,
        string target, Series parent, IReadOnlyDictionary<string, BaseItem> indexed)
    {
        Directory.CreateDirectory(stage);
        var seasons = new List<NativeSeason>();
        Season? cover = null;
        foreach (var release in guide.Releases)
        {
            foreach (var previous in old.Seasons.Where(s => s.AniListId == release.AniListId).OrderBy(s => s.Number))
            {
                var source = (Season)indexed[Path.GetDirectoryName(previous.Videos[0].TargetPath)!];
                if (release.AniListId == guide.Owner && !previous.IsSpecials) cover = source;
                var originals = previous.Videos.ToDictionary(v => v.TargetPath, StringComparer.Ordinal);
                foreach (var video in previous.Videos)
                {
                    if (!IsBelow(video.SourcePath, previous.SourceFolder) || !File.Exists(video.SourcePath)
                        || new FileInfo(video.TargetPath).LinkTarget != video.SourcePath)
                        throw new InvalidOperationException("A registered episode no longer links to its original media.");
                }
                var season = BuildSeason(release, parent, source, previous.Videos.Select(v => (Episode)indexed[v.TargetPath]),
                    null, target, stage, seasons.Count + 1, previous.Title, previous.IsSpecials, originals);
                seasons.Add(season with { SourceFolder = previous.SourceFolder, SourceSeasonId = previous.SourceSeasonId });
            }
        }
        var series = new XElement("tvshow", new XElement("title", guide.Title),
            new XElement("plot", cover?.Overview), ContentTags(parent),
            new XElement("uniqueid", new XAttribute("type", "RyokanFranchise"), guide.FranchiseId));
        if (cover is not null && seasons.Single(s => s.AniListId == guide.Owner && !s.IsSpecials) is { } anchor
            && FranchiseMetadata.Read(guide, anchor.AniListId, anchor.SourceFolder) is { } metadata)
        {
            metadata.Apply(series);
            FranchiseArtwork.Supply(stage, anchor.SourceFolder, cover);
        }
        WriteNfo(Path.Combine(stage, "tvshow.nfo"), series);
        return new NativeLayout(guide.FranchiseId, old.LibraryName, guide.Title, target, seasons.ToArray());
    }

    private static string SeasonTitle(GuideRelease release) =>
        ReleaseNames.FormatMarker(release.Title, release.Format).Success ? release.Title : release.Format switch
    {
        ReleaseFormat.Movie => release.Title + " (Movie)",
        ReleaseFormat.Ova => release.Title + " (OVA)",
        ReleaseFormat.Special => release.Title + " (Special)",
        _ => release.Title
    };

    private static int? SpecialReleaseId(Episode episode, GuideRelease parent)
    {
        var ids = episode.ProviderIds.Where(pair => pair.Key.Equals("AniList", StringComparison.OrdinalIgnoreCase))
            .Select(pair => pair.Value).Distinct().ToArray();
        return ids.Length == 1 && int.TryParse(ids[0], NumberStyles.None, CultureInfo.InvariantCulture, out var id)
            && id > 0 && id != parent.AniListId && id != parent.SourceProviderId ? id : null;
    }

    internal static bool HasProvider(BaseItem item, int id)
    {
        var key = id > 0 ? "AniList" : "MyAnimeList";
        var values = item.ProviderIds.Where(pair => pair.Key.Equals(key, StringComparison.OrdinalIgnoreCase))
            .Select(pair => pair.Value).Distinct().ToArray();
        return values.Length == 1 && int.TryParse(values[0], NumberStyles.None, CultureInfo.InvariantCulture, out var value)
            && value == Math.Abs((long)id);
    }

    private static IEnumerable<string> VideoPaths(string folder) =>
        Directory.EnumerateFiles(folder, "*", new EnumerationOptions
        {
            RecurseSubdirectories = true,
            IgnoreInaccessible = false,
            AttributesToSkip = 0
        }).Where(file => VideoExtensions.Contains(Path.GetExtension(file)));

    internal static HashSet<string> SourceVideos(string folder) => VideoPaths(folder).ToHashSet(StringComparer.Ordinal);

    internal static bool StillCoversSource(string folder, IEnumerable<NativeSeason> seasons)
    {
        try
        {
            var videos = seasons.SelectMany(season => season.Videos).ToArray();
            return SourceVideos(folder).SetEquals(videos.Select(video => video.SourcePath))
                && videos.All(video => File.Exists(video.TargetPath) && new FileInfo(video.TargetPath).LinkTarget == video.SourcePath);
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            return false;
        }
    }

    internal static bool HasNewSourceVideos(NativeLayout layout)
    {
        var added = false;
        try
        {
            foreach (var seasons in layout.Seasons.GroupBy(season => season.SourceFolder, StringComparer.Ordinal))
            {
                var prior = seasons.SelectMany(season => season.Videos).Select(video => video.SourcePath).ToHashSet(StringComparer.Ordinal);
                var files = SourceVideos(seasons.Key);
                if (!files.IsSupersetOf(prior))
                {
                    return false;
                }
                added |= files.Count > prior.Count;
            }
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            return false;
        }

        return added;
    }

    internal static bool IsBelow(string? path, string root) =>
        !string.IsNullOrWhiteSpace(path) && !string.IsNullOrWhiteSpace(root) && Path.IsPathFullyQualified(path)
        && Path.GetFullPath(path).StartsWith(Path.TrimEndingDirectorySeparator(Path.GetFullPath(root)) + Path.DirectorySeparatorChar, StringComparison.Ordinal);

    internal static string PathSegment(string name)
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

    private static void CopyPoster(BaseItem? source, string destination)
    {
        if (source is null)
        {
            return;
        }

        // Copy the image Jellyfin actually displays, including library metadata artwork.
        var poster = SeasonPosters.Original(source.GetImagePath(ImageType.Primary));
        if (!File.Exists(poster))
        {
            poster = new[] { "folder.jpg", "poster.jpg", "folder.png", "poster.png", "folder.webp", "poster.webp" }
                .Select(name => Path.Combine(source.Path, name)).FirstOrDefault(File.Exists);
        }
        if (poster is not null)
        {
            try
            {
                File.Copy(poster, Path.Combine(destination, "folder" + Path.GetExtension(poster)));
            }
            catch (FileNotFoundException)
            {
                // The source image can disappear during a metadata refresh.
            }
        }
    }

    internal static IEnumerable<(string Source, string Target)> Companions(string source, string destination, string targetStem,
        IEnumerable<string>? candidates = null)
    {
        var sourceStem = Path.GetFileNameWithoutExtension(source);
        foreach (var sibling in candidates ?? Directory.EnumerateFiles(Path.GetDirectoryName(source)!))
        {
            var name = Path.GetFileName(sibling);
            if (name.StartsWith(sourceStem + ".", StringComparison.Ordinal)
                && CompanionExtensions.Contains(Path.GetExtension(name)))
            {
                yield return (sibling, Path.Combine(destination, targetStem + name[sourceStem.Length..]));
            }
        }
    }

    private static void LinkCompanions(string source, string destination, string targetStem)
    {
        foreach (var link in Companions(source, destination, targetStem))
            File.CreateSymbolicLink(link.Target, link.Source);
    }
}
