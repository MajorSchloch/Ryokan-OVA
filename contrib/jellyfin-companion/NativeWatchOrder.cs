namespace Jellyfin.Plugin.RyokanCompanion;

// The normal episode link stays in the generated view. Its stable path also
// lets us reverse the projection and restore the original Jellyfin episode ID.
internal sealed record NativeFeature(int ReleaseId, string EpisodePath, string ExtraPath);

internal static class NativeWatchOrder
{
    internal static bool Enrolled(string id) =>
        Plugin.Instance.Configuration.NativeWatchOrderFranchiseIds?.Contains(id, StringComparer.Ordinal) == true;

    internal static NativeFeature[] Desired(FranchiseGuide guide, NativeRegistration group)
    {
        if (guide.Route.Count == 0)
            throw new InvalidOperationException("Ryokan has no explicit watch route.");
        var seasons = group.Layout.Seasons.OrderBy(season => season.Number).ToArray();
        if (seasons.Any(season => season.IsSpecials) || seasons.Select(season => season.AniListId).Distinct().Count() != seasons.Length)
            throw new InvalidOperationException("An attached special has no separate native season.");
        var route = guide.Route.Select(release => release.AniListId).ToArray();
        var main = seasons.Where(season => route.Contains(season.AniListId)).ToArray();
        if (!route.SequenceEqual(main.Select(season => season.AniListId)))
            throw new InvalidOperationException("The available native seasons do not cover the Ryokan route in order.");
        foreach (var (release, season) in guide.Route.Zip(main))
        {
            var next = 1;
            foreach (var video in season.Videos.OrderBy(video => video.Number))
            {
                var end = video.End ?? video.Number;
                if (video.Number != next || end < next || end == int.MaxValue)
                    throw new InvalidOperationException("A required route episode is missing or overlaps another file.");
                next = end + 1;
            }
            if (release.Episodes != next - 1)
                throw new InvalidOperationException("A main release has an unknown or incomplete episode count.");
        }

        var optional = guide.OptionalBranches.SelectMany(branch => branch.Releases)
            .DistinctBy(release => release.AniListId).ToDictionary(release => release.AniListId);
        if (route.Any(optional.ContainsKey))
            throw new InvalidOperationException("Ryokan lists a release as both required and optional.");
        var prior = (group.Features ?? []).ToDictionary(feature => feature.ReleaseId);
        var features = new List<NativeFeature>();
        foreach (var season in seasons.Except(main))
        {
            if (!optional.TryGetValue(season.AniListId, out var release) || release.Episodes != 1
                || release.Format is not (ReleaseFormat.Ova or ReleaseFormat.Special)
                || season.Videos is not [{ Number: 1, End: null or 1 } video])
                throw new InvalidOperationException("An off-route release needs a confirmed one-episode bonus designation.");
            var extra = prior.GetValueOrDefault(release.AniListId)?.ExtraPath ?? Path.Combine(group.Layout.SeriesPath,
                "extras", NativeViewBuilder.PathSegment(release.Title) + Path.GetExtension(video.TargetPath));
            features.Add(new NativeFeature(release.AniListId, video.TargetPath, extra));
        }
        if (features.Select(feature => feature.ExtraPath).Distinct(StringComparer.OrdinalIgnoreCase).Count() != features.Count)
            throw new InvalidOperationException("Two optional releases have the same native feature name.");
        return features.ToArray();
    }
}
