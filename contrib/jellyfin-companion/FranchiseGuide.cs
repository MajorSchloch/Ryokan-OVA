using System.Globalization;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace Jellyfin.Plugin.RyokanCompanion;

public enum ReleaseFormat { Tv, Ona, Ova, Movie, Special, Other }
public enum ReleaseRelation { Main, Prequel, Sequel, SideStory, SpinOff, Recap, Compilation, Alternate, SharedUniverse }

public sealed record GuideRelease(
    int AniListId, string Title,
    [property: JsonRequired] ReleaseFormat Format,
    [property: JsonRequired] ReleaseRelation Relation,
    int? RelatedTo, string? Note);

public sealed record GuideBranch(string Title, IReadOnlyList<GuideRelease> Releases);

public sealed record FranchiseGuide(
    int SchemaVersion, string FranchiseId, string Title, string? RouteNote,
    IReadOnlyList<GuideRelease> Route, IReadOnlyList<GuideBranch> OptionalBranches)
{
    private static readonly JsonSerializerOptions JsonOptions = new(JsonSerializerDefaults.Web)
    {
        Converters = { new JsonStringEnumConverter(JsonNamingPolicy.KebabCaseLower, allowIntegerValues: false) }
    };

    [JsonIgnore]
    public IEnumerable<GuideRelease> Releases => Route.Concat(OptionalBranches.SelectMany(branch => branch.Releases));

    internal static FranchiseGuide? Read(string path)
    {
        if (!File.Exists(path))
        {
            return null;
        }

        using var file = File.OpenRead(path);
        if (file.Length > 256 * 1024)
        {
            throw new InvalidDataException("The franchise guide exceeds 256 KiB.");
        }

        var guide = JsonSerializer.Deserialize<FranchiseGuide>(file, JsonOptions)
            ?? throw new InvalidDataException("The franchise guide is empty.");
        guide.Validate();
        return guide;
    }

    private void Validate()
    {
        if (SchemaVersion != 1 || string.IsNullOrWhiteSpace(Title)
            || FranchiseId is null || !FranchiseId.StartsWith("anilist:", StringComparison.Ordinal)
            || !int.TryParse(FranchiseId.AsSpan(8), NumberStyles.None, CultureInfo.InvariantCulture, out var ownerId)
            || ownerId <= 0 || Route is null || Route.Count == 0 || OptionalBranches is null
            || OptionalBranches.Any(branch => branch is null || string.IsNullOrWhiteSpace(branch.Title)
                || branch.Releases is null || branch.Releases.Count == 0))
        {
            throw new InvalidDataException("Expected a version 1 guide with an AniList franchise ID and an ordered route.");
        }

        var ids = new HashSet<int>();
        foreach (var release in Releases)
        {
            if (release is null || release.AniListId <= 0 || !ids.Add(release.AniListId)
                || string.IsNullOrWhiteSpace(release.Title))
            {
                throw new InvalidDataException("Each release needs a title and a distinct positive AniList ID.");
            }
        }

        if (!ids.Contains(ownerId) || Releases.Any(release =>
                release.RelatedTo is int target && (target == release.AniListId || !ids.Contains(target))))
        {
            throw new InvalidDataException("The franchise owner and relationship targets must be in the guide.");
        }
    }
}
