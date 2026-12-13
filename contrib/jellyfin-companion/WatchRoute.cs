namespace Jellyfin.Plugin.RyokanCompanion;

public sealed record WatchStep(string Title, int? Episode, Guid? ItemId, long PositionTicks, string? Hold);
public sealed record WatchPlan(WatchStep? Next, [property: System.Text.Json.Serialization.JsonIgnore] Guid[] Queue);

internal sealed record WatchFile(int Number, int End, Guid Id, string Name, bool Played, long Position, DateTime? LastPlayed,
    int? SpecialAniListId);

internal static class WatchRoute
{
    internal sealed record Slot(WatchStep Step, bool Played = false, DateTime? LastPlayed = null);

    internal static WatchPlan For(IReadOnlyList<GuideRelease> route, Func<GuideRelease, IReadOnlyList<WatchFile>> files)
    {
        return For(route.SelectMany(release => Slots(release, files(release))).ToArray());
    }

    internal static WatchPlan For(Slot[] slots)
    {
        var resume = slots.Where(slot => !slot.Played && slot.Step.PositionTicks > 0)
            .OrderByDescending(slot => slot.LastPlayed).FirstOrDefault();
        var start = resume is null ? Array.FindIndex(slots, slot => !slot.Played) : Array.IndexOf(slots, resume);
        if (start < 0) return new WatchPlan(null, []);

        var queue = slots.Skip(start).TakeWhile(slot => slot.Step.ItemId.HasValue)
            .Where(slot => !slot.Played).Select(slot => slot.Step.ItemId!.Value).Distinct().ToArray();
        return new WatchPlan(slots[start].Step, queue);
    }

    internal static IEnumerable<Slot> Slots(GuideRelease release, IReadOnlyList<WatchFile> files)
    {
        if (files.Count == 0)
        {
            yield return new Slot(new WatchStep(release.Title, null, null, 0, "This release is unavailable."));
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
