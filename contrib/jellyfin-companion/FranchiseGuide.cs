using System.Globalization;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace Jellyfin.Plugin.RyokanCompanion;

public enum ReleaseFormat { Tv, Ona, Ova, Movie, Special, Other }
public enum ReleaseRelation { Main, Prequel, Sequel, SideStory, SpinOff, Recap, Compilation, Alternate, SharedUniverse }

public sealed record SpecialSource(int ParentId, int Episode, string Title);

public sealed record GuideRelease(
    int AniListId, string Title,
    [property: JsonRequired] ReleaseFormat Format,
    [property: JsonRequired] ReleaseRelation Relation,
    int? RelatedTo, string? Note, int? SourceProviderId = null, string? Alias = null,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] int? Episodes = null,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] SpecialSource? SpecialSource = null,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingDefault)] bool Optional = false);

public sealed record PlaybackStoryline(int AnchorId, string Title, int[] ReleaseIds, int[] RouteIds);

public sealed record GuideBranch(string Title, IReadOnlyList<GuideRelease> Releases);

public sealed record FranchiseGuide(
    int SchemaVersion, string FranchiseId, string Title, string? RouteNote,
    IReadOnlyList<GuideRelease> Route, IReadOnlyList<GuideBranch> OptionalBranches,
    int? OwnerId = null, string? RouteLabel = null, IReadOnlyList<GuideBranch>? Storylines = null,
    IReadOnlyList<int>? ReleaseOrder = null,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] PlaybackStoryline[]? PlaybackStorylines = null,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] string? ParentFranchiseId = null,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingDefault)] bool CuratedReleaseOrder = false,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] string? ReplacesMovieTitle = null,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] int[]? MetadataReleaseIds = null)
{
    internal static readonly JsonSerializerOptions JsonOptions = new(JsonSerializerDefaults.Web)
    {
        Converters = { new JsonStringEnumConverter(JsonNamingPolicy.KebabCaseLower, allowIntegerValues: false) }
    };

    private IEnumerable<GuideRelease> AllReleases =>
        Route.Concat(OptionalBranches.Concat(Storylines ?? []).SelectMany(branch => branch.Releases));

    [JsonIgnore]
    public IEnumerable<GuideRelease> Releases
    {
        get
        {
            var byId = AllReleases.DistinctBy(release => release.AniListId).ToDictionary(release => release.AniListId);
            return ReleaseOrder is null ? byId.Values : ReleaseOrder.Select(id => byId[id]);
        }
    }

    internal int Owner => OwnerId ?? int.Parse(FranchiseId.AsSpan("anilist:".Length), CultureInfo.InvariantCulture);

    // Older catalogs only had an owner. An explicit empty list means the
    // publisher could not identify a safe source. Never guess from season order.
    internal NativeSeason? MetadataSeason(NativeSeason[] seasons)
    {
        var releases = Releases.ToDictionary(r => r.AniListId);
        if (MetadataReleaseIds is { } candidates && (candidates.Distinct().Count() != candidates.Length
            || candidates.Any(id => id == 0 || !releases.TryGetValue(id, out var r)
                || r.SourceProviderId != id || r.Alias is null))) return null;
        foreach (var id in MetadataReleaseIds ?? [Owner])
        {
            var release = releases[id];
            if (MetadataReleaseIds is not null && (release.Optional || release.SpecialSource is not null
                || release.Format == ReleaseFormat.Special || release.Relation is ReleaseRelation.Recap
                    or ReleaseRelation.Compilation or ReleaseRelation.SharedUniverse
                || (!CuratedReleaseOrder && release.Relation is ReleaseRelation.SpinOff or ReleaseRelation.SideStory))) continue;
            var matches = seasons.Where(s => !s.IsSpecials && s.AniListId == id && s.Videos.Length > 0).ToArray();
            if (matches.Length == 0) continue;
            // An enrolled but conflicting identity must be resolved first.
            if (matches is not [var season] || release.SourceProviderId != id || release.Alias is null) return null;
            return season;
        }
        return null;
    }

    // A saved franchise can begin with a numbered sequel. Never use a
    // season-like filename or an unrelated movie to establish membership.
    internal bool CanStartWith(int releaseId) => ParentFranchiseId is not null
        || SeasonSlot(Releases.Single(r => r.AniListId == releaseId), allowBase: false) is not null;

    internal int? SeasonSlot(GuideRelease release, bool allowBase)
    {
        if (!FranchiseId.StartsWith("ryokan:", StringComparison.Ordinal) || ParentFranchiseId is not null
            || release is not { SourceProviderId: not null, Alias: not null, Optional: false,
                Format: ReleaseFormat.Tv or ReleaseFormat.Ona,
                Relation: ReleaseRelation.Main or ReleaseRelation.Sequel or ReleaseRelation.Prequel })
            return null;
        if (allowBase && release.Relation != ReleaseRelation.Sequel
            && release.Title.Equals(Title, StringComparison.OrdinalIgnoreCase))
            return 1;
        return ReleaseNames.ExplicitSeason(Title, release)?.Number;
    }

    // When the catalog owner is an unavailable recap, use only a verified
    // sequence of available seasons. A movie or a gap never bridges two arcs.
    internal GuideRelease[] LocalSeasons(IEnumerable<GuideRelease> available)
    {
        if (CuratedReleaseOrder) return [];
        var matches = available.Select(r => (Release: r, Number: SeasonSlot(r, allowBase: true)))
            .Where(item => item.Number.HasValue).OrderBy(item => item.Number).ToArray();
        if (matches.Length == 0 || matches is [var only] && SeasonSlot(only.Release, allowBase: false) is null)
            return [];
        for (var i = 1; i < matches.Length; i++)
        {
            var (prior, number) = matches[i - 1];
            var (next, following) = matches[i];
            if (following != number + 1
                || !((next.Relation == ReleaseRelation.Sequel && next.RelatedTo == prior.AniListId)
                    || (prior.Relation == ReleaseRelation.Prequel && prior.RelatedTo == next.AniListId)))
                return [];
        }
        return matches.Select(item => item.Release).ToArray();
    }

    internal static FranchiseGuide? Read(string path)
    {
        if (!File.Exists(path))
        {
            return null;
        }

        var guide = ReadJson<FranchiseGuide>(path, 256 * 1024);
        guide.Validate();
        return guide;
    }

    internal static T ReadJson<T>(string path, long maxBytes, JsonSerializerOptions? options = null)
    {
        using var file = File.OpenRead(path);
        if (file.Length > maxBytes)
        {
            throw new InvalidDataException("The franchise catalog exceeds the supported size.");
        }

        return JsonSerializer.Deserialize<T>(file, options ?? JsonOptions)
            ?? throw new InvalidDataException("The franchise catalog is empty.");
    }

    internal static bool IsPlainName(string? name) =>
        !string.IsNullOrWhiteSpace(name) && name is not "." and not ".."
        && !name.Any(c => c is '/' or '\\' || char.IsControl(c));

    internal void Validate()
    {
        if (SchemaVersion != 1 || string.IsNullOrWhiteSpace(Title)
            || !ValidIdentifier(FranchiseId) || Route is null || OptionalBranches is null
            || OptionalBranches.Concat(Storylines ?? []).Any(branch =>
                branch is null || string.IsNullOrWhiteSpace(branch.Title) || branch.Releases is null || branch.Releases.Count == 0)
            || (OwnerId is null && !FranchiseId.StartsWith("anilist:", StringComparison.Ordinal)))
        {
            throw new InvalidDataException("Expected a version 1 franchise guide with a valid identity.");
        }

        var ids = new Dictionary<int, GuideRelease>();
        foreach (var release in AllReleases)
        {
            if (release is null || release.AniListId == 0 || release.SourceProviderId == 0
                || string.IsNullOrWhiteSpace(release.Title) || (release.Alias is not null && !IsPlainName(release.Alias)))
            {
                throw new InvalidDataException("Each release needs a title and stable provider identity.");
            }

            if (ids.TryGetValue(release.AniListId, out var prior) && release != prior with { Note = release.Note })
            {
                throw new InvalidDataException("A release has conflicting definitions in this franchise.");
            }
            ids.TryAdd(release.AniListId, release);
        }

        if (!ids.ContainsKey(Owner) || ids.Values.Any(release => release.Episodes is <= 0 ||
                release.SpecialSource is { } source && (source.ParentId == release.AniListId
                    || !ids.ContainsKey(source.ParentId) || source.Episode < 1 || string.IsNullOrWhiteSpace(source.Title)) ||
                release.RelatedTo is int target && (target == release.AniListId || !ids.ContainsKey(target)))
            || Route.Select(release => release.AniListId).Distinct().Count() != Route.Count
            || (ReleaseOrder is not null &&
                (ReleaseOrder.Count != ids.Count || !ids.Keys.ToHashSet().SetEquals(ReleaseOrder))))
        {
            throw new InvalidDataException("The franchise owner, order, and related releases must match its releases.");
        }
    }

    private static bool ValidIdentifier(string? id)
    {
        if (id is null || id.Length > 48 || !id.Contains(':'))
        {
            return false;
        }
        var separator = id.IndexOf(':');
        var value = id[(separator + 1)..];
        return id[..separator] switch
        {
            "anilist" or "mal" or "storyline" => int.TryParse(value, NumberStyles.None, CultureInfo.InvariantCulture, out var number) && number > 0,
            "ryokan" => Guid.TryParseExact(value, "N", out _),
            _ => false
        };
    }
}

internal sealed record Retirement(long Id, int SourceProviderId, string Alias, string[] Paths, string? Replacement, bool WholeRelease, long? ReplacementBytes);

internal sealed record FranchiseCatalog(int SchemaVersion, FranchiseGuide[] Franchises,
    long? RetirementRevision = null, Retirement[]? Retirements = null, FranchiseGuide[]? RegisteredOnly = null)
{
    internal const string FileName = ".ryokan-franchises.json";

    private static IEnumerable<FranchiseGuide> PlaybackGroups(FranchiseGuide whole)
    {
        if (whole.ParentFranchiseId is not null || whole.FranchiseId.StartsWith("storyline:", StringComparison.Ordinal))
            throw new InvalidDataException("A catalog franchise cannot impersonate a playback storyline.");
        if (whole.PlaybackStorylines is not { Length: > 0 } sections) return [whole];
        var releases = whole.Releases.ToDictionary(r => r.AniListId);
        var remaining = releases.Keys.ToHashSet();
        var result = new List<FranchiseGuide>();
        foreach (var section in sections)
        {
            if (section is null || section.AnchorId <= 0 || string.IsNullOrWhiteSpace(section.Title)
                || section.ReleaseIds is not { Length: > 0 } || section.RouteIds is not { Length: > 0 }
                || section.RouteIds[0] != section.AnchorId || section.ReleaseIds.Contains(whole.Owner)
                || section.ReleaseIds.Any(id => !remaining.Remove(id)))
                throw new InvalidDataException("A playback storyline has an invalid anchor or overlapping releases.");
            var members = section.ReleaseIds.ToHashSet();
            if (section.RouteIds.Distinct().Count() != section.RouteIds.Length || section.RouteIds.Any(id => !members.Contains(id)))
                throw new InvalidDataException("A playback storyline has an invalid watch route.");
            var route = section.RouteIds.Select(id => Local(releases[id], members)).ToArray();
            var extra = section.ReleaseIds.Except(section.RouteIds).Select(id => Local(releases[id], members)).ToArray();
            var child = new FranchiseGuide(1, FormattableString.Invariant($"storyline:{section.AnchorId}"), section.Title, null, route,
                extra.Length == 0 ? [] : [new GuideBranch("Other releases", extra)], section.AnchorId, "Watch sequence",
                ReleaseOrder: section.ReleaseIds, ParentFranchiseId: whole.FranchiseId);
            child.Validate();
            result.Add(child);
        }
        GuideRelease[] Keep(IEnumerable<GuideRelease> rows) => rows.Where(r => remaining.Contains(r.AniListId)).Select(r => Local(r, remaining)).ToArray();
        GuideBranch[] KeepBranches(IEnumerable<GuideBranch> rows) => rows.Select(s => s with { Releases = Keep(s.Releases) }).Where(s => s.Releases.Count > 0).ToArray();
        var parent = whole with { PlaybackStorylines = null, Route = Keep(whole.Route), OptionalBranches = KeepBranches(whole.OptionalBranches),
            MetadataReleaseIds = whole.MetadataReleaseIds?.Where(remaining.Contains).ToArray(),
            Storylines = KeepBranches(whole.Storylines ?? []), ReleaseOrder = whole.Releases.Select(r => r.AniListId).Where(remaining.Contains).ToArray() };
        parent.Validate();
        result.Insert(0, parent);
        return result;
    }

    private static GuideRelease Local(GuideRelease release, HashSet<int> members)
    {
        if (release.SpecialSource is { } source && !members.Contains(source.ParentId))
            throw new InvalidDataException("A storyline cannot separate an attached special from its source.");
        return release.RelatedTo is int id && !members.Contains(id)
            ? release with { RelatedTo = null, Relation = ReleaseRelation.Main } : release;
    }

    internal static FranchiseCatalog Read(string path, NativeRegistry? registered = null)
    {
        var catalog = FranchiseGuide.ReadJson<FranchiseCatalog>(path, 8 * 1024 * 1024);
        if (catalog.SchemaVersion != 1 || catalog.Franchises is null)
        {
            throw new InvalidDataException("Expected a version 1 Ryokan franchise catalog.");
        }

        var enrolled = (registered?.Groups ?? []).Select(g => g.Layout.FranchiseId).ToHashSet(StringComparer.Ordinal);
        var eligible = catalog.Franchises.Concat((catalog.RegisteredOnly ?? [])
            .Where(g => enrolled.Contains(g.FranchiseId))).ToArray();
        var ids = new HashSet<string>(StringComparer.Ordinal);
        foreach (var guide in eligible)
        {
            guide.Validate();
            if (!ids.Add(guide.FranchiseId))
            {
                throw new InvalidDataException("A franchise is listed twice in the catalog.");
            }
        }
        // Finish an ordinary in-flight import under its existing owner first.
        // A later inventory pass can then transfer the complete registered release.
        var projected = eligible.SelectMany(guide =>
        {
            if (guide.PlaybackStorylines is { Length: > 0 } sections && registered?.Groups
                .SingleOrDefault(g => g.Layout.FranchiseId == guide.FranchiseId) is { } previous
                && NativeViewBuilder.HasNewSourceVideos(previous.Layout))
            {
                var embedded = previous.Layout.Seasons.Select(s => s.AniListId).ToHashSet();
                if (sections.Any(s => s is null || s.ReleaseIds is null))
                    throw new InvalidDataException("Invalid published storyline membership.");
                var settled = sections.Where(s => !s.ReleaseIds.Any(embedded.Contains)).ToArray();
                return PlaybackGroups(guide with { PlaybackStorylines = settled.Length == 0 ? null : settled });
            }
            return PlaybackGroups(guide);
        }).ToArray();
        if (projected.Select(guide => guide.FranchiseId).Distinct(StringComparer.Ordinal).Count() != projected.Length)
            throw new InvalidDataException("Two franchises claim the same playback storyline.");
        return catalog with { Franchises = projected, RegisteredOnly = null };
    }
}
