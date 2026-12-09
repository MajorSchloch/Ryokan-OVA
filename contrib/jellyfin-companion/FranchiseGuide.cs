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
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] SpecialSource? SpecialSource = null);

public sealed record GuideBranch(string Title, IReadOnlyList<GuideRelease> Releases);

public sealed record FranchiseGuide(
    int SchemaVersion, string FranchiseId, string Title, string? RouteNote,
    IReadOnlyList<GuideRelease> Route, IReadOnlyList<GuideBranch> OptionalBranches,
    int? OwnerId = null, string? RouteLabel = null, IReadOnlyList<GuideBranch>? Storylines = null,
    IReadOnlyList<int>? ReleaseOrder = null)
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

    internal static T ReadJson<T>(string path, long maxBytes)
    {
        using var file = File.OpenRead(path);
        if (file.Length > maxBytes)
        {
            throw new InvalidDataException("The franchise catalog exceeds the supported size.");
        }

        return JsonSerializer.Deserialize<T>(file, JsonOptions)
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
            "anilist" or "mal" => int.TryParse(value, NumberStyles.None, CultureInfo.InvariantCulture, out var number) && number > 0,
            "ryokan" => Guid.TryParseExact(value, "N", out _),
            _ => false
        };
    }
}

internal sealed record FranchiseCatalog(int SchemaVersion, FranchiseGuide[] Franchises)
{
    internal const string FileName = ".ryokan-franchises.json";

    internal static FranchiseCatalog Read(string path)
    {
        var catalog = FranchiseGuide.ReadJson<FranchiseCatalog>(path, 8 * 1024 * 1024);
        if (catalog.SchemaVersion != 1 || catalog.Franchises is null)
        {
            throw new InvalidDataException("Expected a version 1 Ryokan franchise catalog.");
        }

        var ids = new HashSet<string>(StringComparer.Ordinal);
        foreach (var guide in catalog.Franchises)
        {
            guide.Validate();
            if (!ids.Add(guide.FranchiseId))
            {
                throw new InvalidDataException("A franchise is listed twice in the catalog.");
            }
        }
        return catalog;
    }
}
