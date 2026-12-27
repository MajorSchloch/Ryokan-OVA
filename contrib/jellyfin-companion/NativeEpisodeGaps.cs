using MediaBrowser.Controller.Entities.TV;

namespace Jellyfin.Plugin.RyokanCompanion;

// For stock queues keep the server's own order and progress rules. Only mark
// boundaries within a known, tracked release. The availability document cannot
// add an episode, move it between seasons or make it visible to another viewer.
internal sealed class NativeEpisodeGaps
{
    private readonly List<(int Season, int Episode)> stops = [];

    internal NativeEpisodeGaps(NativeRegistration group, EpisodeAvailability availability,
        IEnumerable<Episode> visible, Func<Guid, bool> checkFile, int? onlySeason = null)
    {
        if (group.Guide is not { } guide || !availability.HasData) return;
        var indexed = visible.ToDictionary(e => e.Path, StringComparer.Ordinal);
        var releases = guide.Releases.ToDictionary(r => r.AniListId);
        foreach (var season in group.Layout.Seasons)
        {
            if (season.IsSpecials || (onlySeason.HasValue && season.Number != onlySeason)
                || !releases.TryGetValue(season.AniListId, out var release)
                || release.Optional || release.SpecialSource is not null
                || group.Features?.Any(f => f.ReleaseId == season.AniListId) == true) continue;

            var covered = new List<(int Start, int End)>();
            foreach (var video in season.Videos)
            {
                if (!indexed.TryGetValue(video.TargetPath, out var item)
                    || item.ParentIndexNumber != season.Number || item.IndexNumber != video.Number
                    || (item.IndexNumberEnd ?? video.Number) != (video.End ?? video.Number)
                    || (checkFile(item.Id) && !EpisodeAvailability.Playable(video))) continue;
                covered.Add((video.Number, video.End ?? video.Number));
            }

            // Do not infer demand from a sparse season number or from gaps in
            // the viewer's permissions. Only Ryokan can declare a wanted slot.
            covered.Sort();
            var index = 0;
            foreach (var number in availability.Monitored(season.AniListId))
            {
                if (number > release.Episodes) continue;
                while (index < covered.Count && covered[index].End < number) index++;
                if (index >= covered.Count || covered[index].Start > number)
                    stops.Add((season.Number, number));
            }
        }
    }

    private static (int, int) Key(Episode item) => (item.ParentIndexNumber ?? 0, item.IndexNumber ?? 0);

    // Keep an explicit start or an existing resume on the far side of the
    // gap. Play All starts at the beginning and cannot jump across it.
    internal bool Allows(Episode? anchor, Episode item)
    {
        var start = anchor is null ? default : Key(anchor);
        var target = Key(item);
        return !stops.Any(stop => stop == target ||
            (stop.CompareTo(start) > 0) != (stop.CompareTo(target) > 0));
    }
}
