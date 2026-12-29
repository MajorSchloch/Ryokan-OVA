using System.Text.RegularExpressions;

namespace Jellyfin.Plugin.RyokanCompanion;

// A storage slot or a position in a route never proves an aired season number.
internal sealed class DisplaySeasons
{
    private readonly Dictionary<int, int> numbers = [];

    // Individual labels may be explicit even when the chain is ambiguous.
    // Only the complete, linked chain can corroborate an uncurated route.
    internal bool ConfirmsRoute { get; }

    internal int? Number(GuideRelease release) =>
        numbers.TryGetValue(release.AniListId, out var number) ? number : null;

    internal DisplaySeasons(FranchiseGuide guide)
    {
        var branches = guide.OptionalBranches.SelectMany(b => b.Releases).Select(r => r.AniListId).ToHashSet();
        var main = guide.Releases.Where(r => !branches.Contains(r.AniListId) && !r.Optional && r.SpecialSource is null
            && r.Format is ReleaseFormat.Tv or ReleaseFormat.Ona
            && r.Relation is ReleaseRelation.Main or ReleaseRelation.Prequel or ReleaseRelation.Sequel).ToArray();
        var family = new Dictionary<int, GuideRelease>();
        var explicitNumbers = new HashSet<int>();
        bool IsParent(string title) => title.Trim().Equals(guide.Title.Trim(), StringComparison.OrdinalIgnoreCase);
        foreach (var release in main)
        {
            var title = release.Title.Trim();
            var alias = Regex.Replace(release.Alias ?? "", @" \([0-9]{4}\)$", "");
            if (Split(title) || Split(alias)) return;
            var explicitNumber = ReleaseNames.ExplicitSeason(guide.Title, release)?.Number;
            var suffix = Suffix(title);
            var folder = Suffix(alias);
            var aliasNumber = ReleaseNames.ExplicitSeason(guide.Title, release with { Title = alias })?.Number
                ?? (IsParent(folder.Root) ? folder.Number : (int?)null);
            int number;
            if (explicitNumber is int n)
            {
                number = n;
                explicitNumbers.Add(n);
            }
            else if (IsParent(title) && release.Relation != ReleaseRelation.Sequel)
                number = 1;
            else if (suffix.Number > 1 && (IsParent(suffix.Root)
                || (release.SourceProviderId.HasValue && aliasNumber == suffix.Number)))
                number = suffix.Number;
            else continue;

            if ((aliasNumber.HasValue && aliasNumber != number) || !family.TryAdd(number, release)) return;
        }

        foreach (var n in explicitNumbers) numbers[family[n].AniListId] = n;
        // A bare suffix alone could name an arc or a different adaptation.
        // Follow only unbranched links from the matching title, including
        // unsaved prequels. A translated title also needs a matching alias.
        if (!family.TryGetValue(1, out var prior)) return;
        var linked = 1;
        for (var n = 2; family.TryGetValue(n, out var next); n++)
        {
            if (!Linked(prior, next) || Linked(next, prior) || main.Any(other =>
                (other != next && Linked(prior, other)) || (other != prior && Linked(other, next)))) break;
            numbers[prior.AniListId] = n - 1;
            numbers[next.AniListId] = n;
            prior = next;
            linked = n;
        }

        // main follows the published release order. Agreement must hold in
        // both directions, including links out of the first and last seasons.
        if (linked < 2 || linked != main.Length || !main.SequenceEqual(guide.Route)) return;
        for (var i = 0; i < main.Length; i++)
        {
            var release = main[i];
            if (family[i + 1] != release) return;
            if (release.Relation == ReleaseRelation.Prequel
                && (i + 1 == main.Length || release.RelatedTo != main[i + 1].AniListId)) return;
            if (release.Relation == ReleaseRelation.Sequel
                && (i == 0 || release.RelatedTo != main[i - 1].AniListId)) return;
            if (release.Relation == ReleaseRelation.Main && release.RelatedTo is not null) return;
        }
        ConfirmsRoute = true;
    }

    private static bool Linked(GuideRelease first, GuideRelease second) =>
        (first.Relation == ReleaseRelation.Prequel && first.RelatedTo == second.AniListId)
        || (second.Relation == ReleaseRelation.Sequel && second.RelatedTo == first.AniListId);

    private static bool Split(string title) => Regex.IsMatch(title, @"\b(?:part|cour)(?:\b|[0-9])",
        RegexOptions.IgnoreCase | RegexOptions.CultureInvariant | RegexOptions.NonBacktracking);

    private static (string Root, int Number) Suffix(string title)
    {
        var split = title.LastIndexOf(' ');
        var suffix = title.AsSpan(split + 1);
        return split > 0 && suffix.Length is 1 or 2 && !suffix.ContainsAnyExceptInRange('0', '9')
            ? (title[..split], int.Parse(suffix, System.Globalization.CultureInfo.InvariantCulture)) : ("", 0);
    }
}
