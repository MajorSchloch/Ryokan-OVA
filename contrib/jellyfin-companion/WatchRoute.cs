namespace Jellyfin.Plugin.RyokanCompanion;

public sealed record WatchStep(string Title, int? Episode, Guid? ItemId, long PositionTicks, string? Hold);
public sealed record WatchPlan(WatchStep? Next, [property: System.Text.Json.Serialization.JsonIgnore] Guid[] Queue,
    [property: System.Text.Json.Serialization.JsonIgnore] Guid? LaterStartId = null);

internal sealed record WatchFile(int Number, int End, Guid Id, string Name, bool Played, long Position, DateTime? LastPlayed,
    int? SpecialAniListId);

internal static class WatchRoute
{
    internal sealed record Slot(WatchStep Step, bool Played = false, DateTime? LastPlayed = null,
        bool MissingRelease = false);

    internal static WatchPlan For(IReadOnlyList<GuideRelease> route, Func<GuideRelease, IReadOnlyList<WatchFile>> files)
    {
        return For(route.SelectMany(release => Slots(release, files(release))).ToArray());
    }

    internal static WatchPlan For(Slot[] slots)
    {
        var resume = slots.Where(slot => !slot.Played && slot.Step.PositionTicks > 0)
            .OrderByDescending(slot => slot.LastPlayed).FirstOrDefault();
        var start = resume is null ? Array.FindIndex(slots, slot => !slot.Played) : Array.IndexOf(slots, resume);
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

    internal static IEnumerable<Slot> Slots(GuideRelease release, IReadOnlyList<WatchFile> files)
    {
        if (files.Count == 0)
        {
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
        var expected = release.Episodes ?? (release.Format == ReleaseFormat.Movie ? 1 : (int?)null);
        foreach (var file in files)
        {
            if (file.Number > next)
            {
                yield return new Slot(new WatchStep(release.Title, next, null, 0, "This episode is unavailable."));
            }
            yield return new Slot(new WatchStep(release.Title, file.Number, file.Id, file.Position, null),
                file.Played, file.LastPlayed);
            next = file.End + 1;
        }
        if (next <= expected)
        {
            yield return new Slot(new WatchStep(release.Title, next, null, 0, "This episode is unavailable."));
        }
        else if (expected is null)
        {
            yield return new Slot(new WatchStep(release.Title, null, null, 0, "The episode total is unknown."));
        }
    }
}
