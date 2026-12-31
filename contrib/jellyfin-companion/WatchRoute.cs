namespace Jellyfin.Plugin.RyokanCompanion;

public sealed record WatchStep(string Title, int? Episode, Guid? ItemId, long PositionTicks, string? Hold,
    [property: System.Text.Json.Serialization.JsonIgnore(Condition = System.Text.Json.Serialization.JsonIgnoreCondition.WhenWritingNull)]
    int? ThroughEpisode = null);
public sealed record WatchPlan(WatchStep? Next, [property: System.Text.Json.Serialization.JsonIgnore] Guid[] Queue,
    [property: System.Text.Json.Serialization.JsonIgnore] Guid? LaterStartId = null);

internal sealed record WatchFile(int Number, int End, Guid Id, string Name, bool Played, long Position, DateTime? LastPlayed,
    int? SpecialAniListId);

internal static class WatchRoute
{
    internal sealed record Slot(WatchStep Step, bool Played = false, DateTime? LastPlayed = null,
        bool MissingRelease = false);

    internal static WatchPlan For(IReadOnlyList<GuideRelease> route, Func<GuideRelease, IReadOnlyList<WatchFile>> files,
        EpisodeAvailability availability, Func<GuideRelease, string?>? absentReason = null, GapFill[]? fills = null)
    {
        IEnumerable<Slot> Steps(GuideRelease release)
        {
            foreach (var slot in Slots(release, files(release), availability))
                yield return slot.MissingRelease && slot.Step.Episode is null && absentReason?.Invoke(release) is { } reason
                    ? slot with { Step = slot.Step with { Hold = reason + "." } } : slot;
        }
        var slots = route.SelectMany(Steps).ToArray();
        return For(slots, ContinuationIndex(route, files, slots, fills));
    }

    // A filled gap remains unwatched and part of Play All. For continuation
    // only, stay with a viewer who has already crossed this specific gap.
    internal static int ContinuationIndex(IReadOnlyList<GuideRelease> route, Func<GuideRelease, IReadOnlyList<WatchFile>> files,
        Slot[] slots, GapFill[]? fills)
    {
        var index = PrequelIndex(route, files);
        if (fills is null) return index;
        for (var i = 1; i + 1 < route.Count; i++)
        {
            if (!fills.Any(fill => fill.Matches(route, i)) || route[i - 1].Optional || route[i].Optional
                || route[i + 1].Optional || files(route[i + 1]).FirstOrDefault() is not { Number: 1, Played: true })
                continue;
            var added = files(route[i]);
            var pending = Array.FindIndex(slots, index, s => !s.Played);
            if (pending >= 0 && Untouched(route[i], added) && slots[pending].Step.ItemId == added[0].Id)
                index = pending + added.Count;
        }
        return index;
    }

    // A prequel can arrive after this viewer started the original series.
    // Only pass a complete, untouched prefix explicitly linked to the next
    // release. The full route stays available for Play All and direct starts.
    private static int PrequelIndex(IReadOnlyList<GuideRelease> route, Func<GuideRelease, IReadOnlyList<WatchFile>> files)
    {
        var index = 0;
        for (var i = 0; i + 1 < route.Count; i++)
        {
            var before = route[i];
            var next = route[i + 1];
            if (before.Relation != ReleaseRelation.Prequel || before.RelatedTo != next.AniListId
                || before.Optional || next.Optional) break;
            var prefix = files(before);
            if (!Untouched(before, prefix)) break;
            index += prefix.Count;
            if (files(next).FirstOrDefault() is { Number: 1, Played: true }) return index;
        }
        return 0;
    }

    private static bool Untouched(GuideRelease release, IReadOnlyList<WatchFile> files)
    {
        var covered = 0;
        foreach (var file in files)
        {
            if (file.Played || file.Position > 0 || file.Number != covered + 1 || file.End < file.Number)
                return false;
            covered = file.End;
        }
        return covered > 0 && covered == (release.Episodes ?? (release.Format == ReleaseFormat.Movie ? 1 : 0));
    }

    internal static WatchPlan For(Slot[] slots, int continuationIndex)
    {
        var resume = slots.Where(slot => !slot.Played && slot.Step.PositionTicks > 0)
            .OrderByDescending(slot => slot.LastPlayed).FirstOrDefault();
        var start = resume is null ? Array.FindIndex(slots, continuationIndex, slot => !slot.Played) : Array.IndexOf(slots, resume);
        // A viewer may already have started the next release themselves. Only
        // pass whole unavailable releases followed by watched progress. Never
        // step over an unwatched file, a missing episode or an unknown total.
        while (start >= 0 && slots[start].MissingRelease)
        {
            var later = start + 1;
            while (later < slots.Length && slots[later].MissingRelease) later++;
            var next = slots.ElementAtOrDefault(later);
            var first = next?.Step.Episode == 1 ? next.Step.ItemId : null;
            if (first.HasValue && next is { Played: true })
            {
                var pending = Array.FindIndex(slots, later, slot => !slot.Played);
                if (pending >= 0)
                {
                    start = pending;
                    continue;
                }
            }

            var gap = slots[start].Step;
            var others = later - start - 1;
            if (others > 0) gap = gap with { Hold = gap.Hold + (others == 1
                ? " One more release is unavailable." : $" {others} more releases are unavailable.") };
            if (next is { Played: true } || (next is null && start > 0))
                gap = gap with { Hold = gap.Hold + " You’ve watched everything available on this route." };

            // Open a later release's details only by explicit choice. Keep it
            // out of the automatic queue and the Watch next play command.
            return new WatchPlan(gap, [], next is { Played: false } ? first : null);
        }
        if (start < 0) return new WatchPlan(null, []);

        var queue = slots.Skip(start).TakeWhile(slot => slot.Step.ItemId.HasValue)
            .Where(slot => !slot.Played).Select(slot => slot.Step.ItemId!.Value).Distinct().ToArray();
        return new WatchPlan(slots[start].Step, queue);
    }

    internal static IEnumerable<Slot> Slots(GuideRelease release, IReadOnlyList<WatchFile> files,
        EpisodeAvailability availability)
    {
        IEnumerable<Slot> Gaps(int start, int end)
        {
            // A long season needs one line per run of equal status, even
            // when different transfers occupy consecutive missing slots.
            while (start <= end)
            {
                var status = availability.Status(release.AniListId, start);
                var last = start;
                while (last < end && last < EpisodeAvailability.MaxEpisode
                    && availability.Status(release.AniListId, last + 1) == status) last++;
                if (last >= EpisodeAvailability.MaxEpisode && last < end && status is null) last = end;
                if (status != "unmonitored")
                    yield return new Slot(new WatchStep(release.Title, start, null, 0,
                        EpisodeAvailability.Reason(status), last > start ? last : null));
                if (last == end) yield break;
                start = last + 1;
            }
        }

        var expected = release.Episodes ?? (release.Format == ReleaseFormat.Movie ? 1 : (int?)null);
        if (files.Count == 0)
        {
            if (expected is int count && availability.Status(release.AniListId, 1) is not null)
            {
                if (Gaps(1, count).FirstOrDefault() is { } first) yield return first with { MissingRelease = true };
                yield break;
            }
            var kind = (release.Relation, release.Format) switch
            {
                (ReleaseRelation.Recap, _) => "recap",
                (ReleaseRelation.Prequel, ReleaseFormat.Movie) => "prequel movie",
                (ReleaseRelation.Prequel, _) => "prequel",
                (_, ReleaseFormat.Movie) => "movie",
                (_, ReleaseFormat.Ova) => "OVA",
                (_, ReleaseFormat.Special) => "special",
                _ => "release"
            };
            yield return new Slot(new WatchStep(release.Title, null, null, 0, $"This {kind} is unavailable."),
                MissingRelease: true);
            yield break;
        }
        var next = 1;
        foreach (var file in files)
        {
            foreach (var gap in Gaps(next, file.Number - 1)) yield return gap;
            yield return new Slot(new WatchStep(release.Title, file.Number, file.Id, file.Position, null),
                file.Played, file.LastPlayed);
            next = file.End + 1;
        }
        if (expected is int total)
        {
            foreach (var tail in Gaps(next, total)) yield return tail;
        }
        else
        {
            foreach (var tail in Gaps(next, availability.Monitored(release.AniListId).LastOrDefault())) yield return tail;
            yield return new Slot(new WatchStep(release.Title, null, null, 0, "The episode total is unknown."));
        }
    }
}
