using System.Text.RegularExpressions;

namespace Jellyfin.Plugin.RyokanCompanion;

// These strings are for display only. Neither the season slot nor a release's
// position in the guide tells us its season number.
internal sealed class ReleaseNames
{
    private readonly Dictionary<int, string> titles;
    internal DisplaySeasons Seasons { get; }

    internal ReleaseNames(FranchiseGuide guide)
    {
        Seasons = new DisplaySeasons(guide);
        var releases = guide.Releases.ToArray();
        var owner = releases.First(r => r.AniListId == guide.Owner);
        var series = guide.Title.Trim();
        var main = owner.Title.Trim();
        // Two separate numbered arcs both have a "Season 2". Preserve the
        // arc names even if one of them also happens to own the franchise.
        var branches = guide.OptionalBranches.SelectMany(b => b.Releases).Select(r => r.AniListId).ToHashSet();
        bool MainTitle(GuideRelease r) => r.Format is ReleaseFormat.Tv or ReleaseFormat.Ona
            && !r.Optional && !branches.Contains(r.AniListId) && r.SpecialSource is null
            && (r.Relation is ReleaseRelation.Main or ReleaseRelation.Prequel or ReleaseRelation.Sequel || r == owner);
        var seasons = releases.Where(MainTitle)
            .ToDictionary(r => r.AniListId, r => SeasonNumber(r.Title.Trim()));
        var roots = releases.Where(r => seasons.GetValueOrDefault(r.AniListId).Number == "2")
            .Select(r => seasons[r.AniListId].Root).ToHashSet(StringComparer.OrdinalIgnoreCase);
        var longFamily = Subtitle(main, series) is not null;
        var numbered = seasons.ContainsKey(guide.Owner) && roots.Count == 1 && roots.Contains(main)
            && (main.Equals(series, StringComparison.OrdinalIgnoreCase) || longFamily);
        titles = new Dictionary<int, string>();
        foreach (var release in releases)
        {
            var title = release.Title.Trim();
            if (MainTitle(release) && ExplicitSeason(series, release) is { } explicitSeason)
                title = explicitSeason.Label;
            else if (Seasons.Number(release) is int display)
                title = $"Season {display}";
            else if (numbered && release == owner)
                title = "Season 1";
            else if (numbered && (guide.CuratedReleaseOrder || longFamily) && guide.Route.Contains(release)
                && seasons.TryGetValue(release.AniListId, out var season)
                && main.Equals(season.Root, StringComparison.OrdinalIgnoreCase))
                title = $"Season {season.Number}";
            else if (release.SpecialSource is { } source)
                title = source.Title.Trim();
            else
                title = Subtitle(title, main) ?? Subtitle(title, series) ?? title;
            titles[release.AniListId] = title;
        }

        // Keep the original arc qualifier if trimming would make two releases
        // indistinguishable, even when only one is currently in the library.
        foreach (var duplicate in releases.GroupBy(r => titles[r.AniListId], StringComparer.OrdinalIgnoreCase)
            .Where(group => group.Count() > 1).ToArray())
            foreach (var release in duplicate) titles[release.AniListId] = release.Title;
    }

    internal string Title(GuideRelease release) => titles[release.AniListId];

    // A folder may use " - " where the original release has a colon. Only
    // shorten a complete season designation following the exact parent title.
    // A bare number is ambiguous without the numbered family checked above.
    internal static (int Number, string Label)? ExplicitSeason(string series, GuideRelease release)
    {
        if (release.Format is not (ReleaseFormat.Tv or ReleaseFormat.Ona)) return null;
        var match = Regex.Match(release.Title.Trim(),
            @"^(?<parent>.+?) +(?:(?:season +|s)0?(?<number>[1-9][0-9]?)|(?<number>[1-9][0-9]?)(?:st|nd|rd|th) +season)(?: *[:：–—-] *(?<subtitle>.+))?$",
            RegexOptions.IgnoreCase | RegexOptions.CultureInvariant | RegexOptions.NonBacktracking);
        if (!match.Success) return null;
        static string Normal(string text) => Regex.Replace(text.Trim(), @"\s*[:：–—]\s*", " - ");
        if (!Normal(series).Equals(Normal(match.Groups["parent"].Value), StringComparison.OrdinalIgnoreCase))
            return null;
        var number = int.Parse(match.Groups["number"].Value, System.Globalization.CultureInfo.InvariantCulture);
        var label = "Season " + match.Groups["number"].Value;
        var subtitle = match.Groups["subtitle"].Value.Trim().TrimEnd('-', '–', '—').TrimEnd();
        if (subtitle.Length == 0) return (number, label);
        return char.IsDigit(subtitle[0]) ? null : (number, $"{label} – {subtitle}");
    }

    // A standalone format at the end or before a subtitle already labels
    // the release. A title like "Nova" should still get its OVA marker.
    internal static Match FormatMarker(string title, ReleaseFormat format) =>
        format is ReleaseFormat.Movie or ReleaseFormat.Ova or ReleaseFormat.Special or ReleaseFormat.Ona
        ? Regex.Match(title, $@"\b(?<optional>Optional\s+)?{format}s?[)\]]?(?:$|\s*[:：–—]|\s+-\s+)",
            RegexOptions.IgnoreCase | RegexOptions.CultureInvariant | RegexOptions.NonBacktracking)
        : Match.Empty;

    internal string Label(GuideRelease release)
    {
        var title = Title(release);
        var marker = FormatMarker(title, release.Format);
        if (marker.Success)
            return release.Optional && !marker.Groups["optional"].Success ? $"{title} · Optional" : title;
        var format = release.Format switch
        {
            ReleaseFormat.Movie => release.Optional ? "Optional movie" : "Movie",
            ReleaseFormat.Ova => release.Optional ? "Optional OVA" : "OVA",
            ReleaseFormat.Special => release.Optional ? "Optional special" : "Special",
            ReleaseFormat.Ona => release.Optional ? "Optional ONA" : "ONA",
            _ => release.Optional ? "Optional" : null
        };
        return format is null ? title : $"{title} · {format}";
    }

    private static string? Subtitle(string title, string prefix)
    {
        if (!title.StartsWith(prefix, StringComparison.OrdinalIgnoreCase)) return null;
        var rest = title[prefix.Length..].TrimStart();
        if (rest.Length < 2 || rest[0] is not (':' or '-' or '–' or '—' or '：')) return null;
        if (rest[0] == '-' && title[prefix.Length] == '-' && !char.IsWhiteSpace(rest[1])) return null;
        var subtitle = rest[1..].Trim();
        return subtitle.Length == 0 ? null : subtitle;
    }

    private static (string Root, string Number) SeasonNumber(string title)
    {
        var match = Regex.Match(title,
            @" +(?:season +(?<n>[1-9][0-9]?)|(?<n>[1-9][0-9]?)(?:(?:st|nd|rd|th) +season)?)$",
            RegexOptions.IgnoreCase | RegexOptions.CultureInvariant | RegexOptions.NonBacktracking);
        return match.Success ? (title[..match.Index], match.Groups["n"].Value) : ("", "");
    }
}
