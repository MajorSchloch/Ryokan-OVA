using MediaBrowser.Controller.Entities.TV;

namespace Jellyfin.Plugin.RyokanCompanion;

internal enum RouteCheck { PlayAll, NextUp, Index }

// Keep storage slots and Jellyfin IDs stable. Resolve only the episodes that
// Jellyfin returned for this viewer, against the same manifest as the Web guide.
internal sealed class NativePlaybackRoute(WatchRoute.Slot[] main, WatchRoute.Slot[][] optional, int continuationIndex)
{
    // A late import takes a free storage slot. For an uncurated series require
    // independent agreement from the guide, numbered links and registered
    // sources. Never infer an order for a mixture of seasons and extras.
    internal static bool HasOrder(NativeRegistration group)
    {
        if (group.Guide is not { ReleaseOrder: not null, Route: not null } guide) return false;
        if (guide.CuratedReleaseOrder) return true;
        var seasons = group.Layout.Seasons;
        if (seasons.Length < 2 || seasons.Length > guide.Route.Count || group.Features is { Length: > 0 }) return false;

        var byRelease = new Dictionary<int, NativeSeason>();
        var slots = new HashSet<int>();
        var sources = new HashSet<string>(StringComparer.Ordinal);
        foreach (var season in seasons)
            if (season.IsSpecials || season.Number <= 0 || season.Videos.Length == 0
                || !slots.Add(season.Number) || !sources.Add(season.SourceFolder)
                || !byRelease.TryAdd(season.AniListId, season)) return false;

        // A newly announced sequel may have no files yet. Match the entire
        // local prefix without skipping over a release to connect two others.
        var previous = 0;
        var late = false;
        foreach (var release in guide.Route.Take(seasons.Length))
        {
            if (release is null || !byRelease.Remove(release.AniListId, out var season)
                || release.SourceProviderId != release.AniListId || release.Alias is null
                || release.Alias != Path.GetFileName(season.SourceFolder)
                || (byRelease.Count > 0 && release.Episodes is null)
                || season.Videos.Any(v => (v.End ?? v.Number) > release.Episodes)) return false;
            late |= season.Number < previous;
            previous = season.Number;
        }
        if (!late) return false;
        // Next Up evaluates many groups in one call. Invalid evidence belongs
        // to this series alone and cannot disable routing for the others.
        try { guide.Validate(); }
        catch (InvalidDataException) { return false; }
        return new DisplaySeasons(guide).ConfirmsRoute;
    }

    internal static bool Eligible(NativeRegistration group)
    {
        if (GuideSequence.Recovered(group) is not null) return true;
        if (group.Guide is not { Route.Count: > 0 } guide || !HasOrder(group)
            || guide.Route.Any(release => release.Optional))
            return false;

        // Avoid changing Jellyfin's progress rules for already aligned series
        // (including intentionally sparse episode numbering and migrated extras).
        return !GuideSequence.MatchesShelf(group, guide);
    }

    internal static NativePlaybackRoute? Resolve(NativeRegistration group, EpisodeAvailability availability, IReadOnlyList<Episode> episodes,
        Func<Episode, (bool Played, long Position, DateTime? LastPlayed)> playback, RouteCheck check = RouteCheck.PlayAll)
    {
        var guide = group.Guide!;
        guide.Validate();
        var releases = guide.Releases.ToDictionary(release => release.AniListId);
        var recovered = GuideSequence.Recovered(group);
        var route = recovered ?? guide.Route;
        var fills = recovered is null ? null : group.GapFills;
        var required = route.Select(release => release.AniListId).ToHashSet();
        // Play All checks every file and the index audit reads no files.
        // Only Next Up needs the additional prequel and gap-fill set.
        var checkFiles = check == RouteCheck.NextUp
            ? route.TakeWhile(r => r.Relation == ReleaseRelation.Prequel).Select(r => r.AniListId).ToHashSet()
            : null;
        if (fills is not null) checkFiles?.UnionWith(fills.Select(fill => fill.ReleaseId));
        var byPath = episodes.ToDictionary(item => item.Path, StringComparer.Ordinal);
        var files = new Dictionary<int, List<WatchFile>>();
        var matched = new HashSet<Guid>();
        foreach (var season in group.Layout.Seasons)
        {
            foreach (var video in season.Videos.OrderBy(video => video.Number))
            {
                if (!byPath.TryGetValue(video.TargetPath, out var item)) continue;
                var end = video.End ?? video.Number;
                if (item.ParentIndexNumber != season.Number || item.IndexNumber != video.Number
                    || (item.IndexNumberEnd ?? video.Number) != end || end < video.Number
                    || item.PrimaryVersionId.HasValue || !matched.Add(item.Id)) return null;

                if ((check == RouteCheck.PlayAll || checkFiles?.Contains(season.AniListId) == true)
                    && !EpisodeAvailability.Playable(video)) continue;
                var data = playback(item);
                var file = new WatchFile(video.Number, end, item.Id, item.Name,
                    data.Played, data.Position, data.LastPlayed, video.SpecialAniListId);
                var id = season.AniListId;
                if (season.IsSpecials)
                {
                    var candidates = releases.Values.Where(release =>
                        FranchiseLibrary.MatchesSpecial(release, id, file)).ToArray();
                    if (candidates.Length != 1 || group.Layout.Seasons.Any(other =>
                        !other.IsSpecials && other.AniListId == candidates[0].AniListId)) return null;
                    id = candidates[0].AniListId;
                    file = file with { Number = 1, End = 1 };
                }

                // A branch or a format alone never establishes optionality.
                if (!releases.TryGetValue(id, out var release) || (!required.Contains(id) && !release.Optional)
                    || file.End > release.Episodes) return null;
                if (!files.TryGetValue(id, out var list)) files.Add(id, list = []);
                if (list.Count > 0 && list[^1].End >= file.Number) return null;
                list.Add(file);
            }
        }
        if (matched.Count != episodes.Count) return null;

        IReadOnlyList<WatchFile> Files(GuideRelease release) => files.GetValueOrDefault(release.AniListId) ?? [];
        var main = route.SelectMany(release => WatchRoute.Slots(release, Files(release), availability)).ToArray();
        var extras = files.Where(pair => !required.Contains(pair.Key))
            .Select(pair => WatchRoute.Slots(releases[pair.Key], pair.Value, availability).ToArray()).ToArray();
        return new NativePlaybackRoute(main, extras, WatchRoute.ContinuationIndex(route, Files, main, fills));
    }

    internal Guid? Next => WatchRoute.For(main, continuationIndex).Next?.ItemId;

    // The audit completes releases in order, so a viewer has never watched
    // ahead of a late prequel or gap fill. Reuse the validated slots for this
    // snapshot but still run the normal Next Up decision on simulated history.
    internal Guid? NextAfter(IReadOnlySet<Guid> completed)
    {
        var progress = main.Select(slot => slot.Step.ItemId is Guid id && completed.Contains(id)
            ? slot with { Played = true } : slot).ToArray();
        return WatchRoute.For(progress, continuationIndex).Next?.ItemId;
    }

    // Explicit starts (including replays) may enter a later segment. Never cross
    // a required gap, or carry an explicit bonus selection into a different arc.
    internal Guid[] Segment(Guid? anchor)
    {
        var slots = main;
        var index = 0;
        if (anchor.HasValue)
        {
            slots = optional.FirstOrDefault(branch => branch.Any(s => s.Step.ItemId == anchor)) ?? main;
            index = Array.FindIndex(slots, slot => slot.Step.ItemId == anchor);
            if (index < 0) return [];
            while (index > 0 && slots[index - 1].Step.ItemId.HasValue) --index;
        }
        return slots.Skip(index).TakeWhile(slot => slot.Step.ItemId.HasValue)
            .Select(slot => slot.Step.ItemId!.Value).ToArray();
    }
}
