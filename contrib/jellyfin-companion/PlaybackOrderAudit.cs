using MediaBrowser.Controller.Entities.TV;

namespace Jellyfin.Plugin.RyokanCompanion;

internal enum OrderStatus { Verified, Waiting, Conflict }

// Compare item IDs, never titles or the numeric order of late storage slots.
// This is an index check. File availability and viewer permissions are still
// rechecked when playing. No user is impersonated or marked played here.
internal static class PlaybackOrderAudit
{
    internal static OrderStatus Check(NativeRegistration group, EpisodeAvailability availability,
        IReadOnlyList<Season> seasons, IReadOnlyList<Episode> episodes)
    {
        if (group.Guide is not { } guide) return OrderStatus.Waiting;
        var assignments = group.Layout.Seasons.Where(s => !s.IsSpecials).ToDictionary(s => s.AniListId, s => s.Number);
        var releases = guide.Releases.ToDictionary(r => r.AniListId);
        var (route, _, _) = FranchiseLibrary.DisplayRoute(guide, assignments, releases, group);
        var slots = group.Layout.Seasons.Where(s => group.Features?.Any(f => f.ReleaseId == s.AniListId) != true)
            .ToDictionary(s => s.Number);
        if (slots.Count != seasons.Count || episodes.Count == 0) return OrderStatus.Waiting;
        if (seasons.Select(s => s.IndexNumber).Distinct().Count() != seasons.Count
            || episodes.Select(e => e.Path).Distinct(StringComparer.Ordinal).Count() != episodes.Count
            || episodes.Select(e => e.Id).Distinct().Count() != episodes.Count) return OrderStatus.Conflict;

        var byPath = episodes.ToDictionary(item => item.Path, StringComparer.Ordinal);
        var files = new Dictionary<int, IReadOnlyList<WatchFile>>();
        var specials = new List<(int Parent, WatchFile File)>();
        var physical = seasons.OrderBy(s => s.IndexNumber).ToArray();
        foreach (var parent in physical)
        {
            if (parent.IndexNumber is not int number || !slots.TryGetValue(number, out var season))
                return OrderStatus.Conflict;
            var found = new List<WatchFile>();
            foreach (var video in season.Videos.OrderBy(v => v.Number))
            {
                if (!byPath.Remove(video.TargetPath, out var item)) return OrderStatus.Waiting;
                var end = video.End ?? video.Number;
                if (item.SeriesId != parent.ParentId || item.ParentId != parent.Id
                    || Path.GetDirectoryName(video.TargetPath) != Path.TrimEndingDirectorySeparator(parent.Path)
                    || item.ParentIndexNumber != number || item.IndexNumber != video.Number
                    || (item.IndexNumberEnd ?? item.IndexNumber) != end || end < video.Number
                    || (found.Count > 0 && found[^1].End >= video.Number)) return OrderStatus.Conflict;
                found.Add(new(video.Number, end, item.Id, item.Name, false, 0, null, video.SpecialAniListId));
            }
            if (season.IsSpecials) specials.AddRange(found.Select(file => (season.AniListId, file)));
            else files.Add(season.AniListId, found);
        }
        if (byPath.Count != 0) return OrderStatus.Waiting;

        var shelf = SeasonDisplayOrder.Order(group, physical, s => s.IndexNumber);
        if (shelf is not null)
        {
            var required = route.Where(r => !r.Optional && files.ContainsKey(r.AniListId)).Select(r => r.AniListId).ToArray();
            var shown = shelf.Select(s => slots[s.IndexNumber!.Value]).Where(s => !s.IsSpecials)
                .Select(s => s.AniListId).Where(required.Contains);
            if (!shown.SequenceEqual(required)) return OrderStatus.Conflict;
        }

        if (!NativePlaybackRoute.Eligible(group))
            return CheckStock(group, availability, episodes, slots, releases, files);

        // Independent guide projection. Optional shelves and attached bonuses
        // must never leak into a main queue. A gap legitimately ends a segment.
        foreach (var (id, file) in FranchiseLibrary.UniqueSpecials(releases.Values, specials))
            if (!assignments.ContainsKey(id)) files[id] = [file with { Number = 1, End = 1 }];
        IReadOnlyList<WatchFile> Files(GuideRelease release) => files.GetValueOrDefault(release.AniListId) ?? [];
        var expected = WatchRoute.For(route, Files, availability);
        var native = NativePlaybackRoute.Resolve(group, availability, episodes, _ => default, RouteCheck.Index);
        if (native is null || native.Next != expected.Next?.ItemId || !native.Segment(null).SequenceEqual(expected.Queue))
            return OrderStatus.Conflict;

        // Finish each playable release in memory and compare the next item
        // across the boundary, including the stop at a missing episode.
        var played = new HashSet<Guid>();
        foreach (var release in route)
        {
            var current = Files(release);
            if (current.Count == 0 || !expected.Queue.Contains(current[^1].Id)) break;
            played.UnionWith(current.Select(file => file.Id));
            var progress = NativePlaybackRoute.Resolve(group, availability, episodes,
                item => (played.Contains(item.Id), 0, null), RouteCheck.Index);
            Guid? next = played.Count < expected.Queue.Length ? expected.Queue[played.Count] : null;
            if (progress is null || progress.Next != next) return OrderStatus.Conflict;
        }
        return OrderStatus.Verified;
    }

    // Jellyfin owns ordering for uncurated branches, skipped releases and
    // incomplete chains. Only a monitored hole within a local release stops
    // stock playback. Check both Play All and a new start after each boundary.
    private static OrderStatus CheckStock(NativeRegistration group, EpisodeAvailability availability,
        IReadOnlyList<Episode> episodes, Dictionary<int, NativeSeason> slots, Dictionary<int, GuideRelease> releases,
        Dictionary<int, IReadOnlyList<WatchFile>> files)
    {
        var gaps = new NativeEpisodeGaps(group, availability, episodes, _ => false);
        var indexed = episodes.ToDictionary(e => e.Id);
        var expected = new List<Guid>();
        Episode? previous = null;
        var stopped = false;
        var boundary = false;
        foreach (var season in slots.Values.OrderBy(s => s.Number))
        {
            if (season.IsSpecials) continue;
            var release = releases[season.AniListId];
            // Compare each local release with the actual guide, including
            // multi-episode files. No route is inferred between branches.
            foreach (var slot in WatchRoute.Slots(release, files[season.AniListId], availability))
            {
                if (slot.Step.ItemId is not Guid id)
                {
                    if (!release.Optional && release.SpecialSource is null && slot.Step.Episode is int number
                        && availability.Status(release.AniListId, number) is not null)
                        stopped = boundary = true;
                    continue;
                }
                var item = indexed[id];
                if (!stopped) expected.Add(id);
                if (gaps.Allows(previous, item) == boundary) return OrderStatus.Conflict;
                previous = item;
                boundary = false;
            }
        }
        // The inventory query supplies the actual SortName order.
        var queue = gaps.Queue(group, episodes.Select(e => e.Id), indexed, null, series: true);
        // Stock Jellyfin can interleave attached specials by their air dates.
        // Only compare the ordered regular items on that shelf.
        return queue.Where(id => !slots[indexed[id].ParentIndexNumber!.Value].IsSpecials).SequenceEqual(expected)
            ? OrderStatus.Verified : OrderStatus.Conflict;
    }
}
