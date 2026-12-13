using System.Text.RegularExpressions;

namespace Jellyfin.Plugin.RyokanCompanion;

// These strings are for display only. Neither the season slot nor a release's
// position in the guide tells us its season number.
internal sealed class ReleaseNames
{
    private readonly Dictionary<int, string> titles;

    internal ReleaseNames(FranchiseGuide guide)
    {
        var releases = guide.Releases.ToArray();
        var owner = releases.First(r => r.AniListId == guide.Owner);
        var series = guide.Title.Trim();
        var main = owner.Title.Trim();
        // Two separate numbered arcs both have a "Season 2". Preserve the
        // arc names even if one of them also happens to own the franchise.
        var seasons = releases.Where(r => r.Format is ReleaseFormat.Tv or ReleaseFormat.Ona)
            .ToDictionary(r => r.AniListId, r => SeasonNumber(r.Title.Trim()));
        var roots = releases.Where(r => !r.Optional && seasons.GetValueOrDefault(r.AniListId).Number == "2")
            .Select(r => seasons[r.AniListId].Root).ToHashSet(StringComparer.OrdinalIgnoreCase);
        var numbered = seasons.ContainsKey(guide.Owner) && roots.Count == 1 && roots.Contains(main)
            && (main.Equals(series, StringComparison.OrdinalIgnoreCase) || Subtitle(main, series) is not null);
        titles = new Dictionary<int, string>();
        foreach (var release in releases)
        {
            var title = release.Title.Trim();
            if (numbered && release == owner)
                title = "Season 1";
            else if (numbered && seasons.TryGetValue(release.AniListId, out var season)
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

    internal string Label(GuideRelease release)
    {
        var format = release.Format switch
        {
            ReleaseFormat.Movie => release.Optional ? "Optional movie" : "Movie",
            ReleaseFormat.Ova => release.Optional ? "Optional OVA" : "OVA",
            ReleaseFormat.Special => release.Optional ? "Optional special" : "Special",
            ReleaseFormat.Ona => release.Optional ? "Optional ONA" : "ONA",
            _ => release.Optional ? "Optional" : null
        };
        var title = Title(release);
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
