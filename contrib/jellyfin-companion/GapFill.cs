namespace Jellyfin.Plugin.RyokanCompanion;

// Remember a hole between two enrolled releases. A new sort order or a
// refresh of an existing file cannot establish that a release arrived late.
internal sealed record GapFill(int Before, int ReleaseId, int After)
{
    internal static GapFill[]? Record(NativeRegistration? previous, NativeLayout layout)
    {
        if (previous?.Guide is not { RouteLabel: "Release order", CuratedReleaseOrder: false } guide
            || previous.Layout.SeriesPath != layout.SeriesPath || previous.Layout.FranchiseId != layout.FranchiseId)
            return null;
        var old = previous.Layout.Seasons.Where(s => !s.IsSpecials).ToDictionary(s => s.AniListId, s => s.Number);
        var current = layout.Seasons.Where(s => !s.IsSpecials).Select(s => s.AniListId).ToHashSet();
        bool Enrolled(int id) => old.ContainsKey(id) && current.Contains(id);
        var result = (previous.GapFills ?? []).Where(fill => Enrolled(fill.Before)
            && Enrolled(fill.ReleaseId) && Enrolled(fill.After)).ToList();
        if (current.Any(id => !old.ContainsKey(id)))
        {
            var (route, _, _) = FranchiseLibrary.DisplayRoute(guide, old, guide.Releases.ToDictionary(r => r.AniListId), previous);
            for (var i = 1; i + 1 < route.Count; i++)
            {
                var id = route[i].AniListId;
                if (old.ContainsKey(id) || !current.Contains(id) || route[i].Optional
                    || route[i - 1].Optional || route[i + 1].Optional) continue;
                var before = route[i - 1].AniListId;
                var after = route[i + 1].AniListId;
                if (Enrolled(before) && Enrolled(after))
                    result.Add(new(before, id, after));
            }
        }
        return result.Count == 0 ? null : result.ToArray();
    }

    internal bool Matches(IReadOnlyList<GuideRelease> route, int index) =>
        index > 0 && index + 1 < route.Count && route[index - 1].AniListId == Before
        && route[index].AniListId == ReleaseId && route[index + 1].AniListId == After;
}
