using System.Text.Json.Serialization;
using Jellyfin.Database.Implementations.Entities;
using MediaBrowser.Controller.Dto;
using MediaBrowser.Controller.Entities.TV;

namespace Jellyfin.Plugin.RyokanCompanion;

// Title is the next release in a series Play All started at the current
// release, independent of this viewer's resume point or Watch next command.
public sealed record CounterRoute(string? Title, string[] OptionalBefore,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] string? Missing = null,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingDefault)] bool OutsideGuide = false,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] string? GuideTitle = null,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] string? Waiting = null,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] string? MissingReason = null);

public sealed partial class FranchiseLibrary
{
    private static bool HasAttachment(NativeRegistration group, GuideRelease release) =>
        release.SpecialSource is not null || group.Layout.Seasons.Any(s =>
            s.IsSpecials && s.Videos.Any(v => v.SpecialAniListId == release.AniListId))
        || group.Features?.Any(f => f.ReleaseId == release.AniListId) == true;

    // Match Jellyfin's GetEpisodes result before Companion applies its queue
    // filter. Folder order alone misses aired specials and late additions.
    private static Episode[] PlayAllEpisodes(Series series, User user) =>
        series.GetEpisodes(user, DtoOptions.StoredColumnsOnly, user.DisplayMissingEpisodes)
            .OfType<Episode>().Where(e => !e.IsMissingEpisode).ToArray();

    internal static Dictionary<int, CounterRoute> SeasonTransitions(NativeRegistration group, FranchiseGuide guide,
        IReadOnlyList<GuideRelease> route, ReleaseNames names, EpisodeAvailability availability,
        Guid seriesId, IReadOnlyDictionary<int, Season> parents, Episode[] stock, Func<GuideRelease, bool> visibleExtra,
        int? only = null)
    {
        var result = new Dictionary<int, CounterRoute>();
        if (stock.Length == 0 || stock.Any(e => e.SeriesId != seriesId || string.IsNullOrEmpty(e.Path))
            || stock.DistinctBy(e => e.Id).Count() != stock.Length
            || stock.DistinctBy(e => e.Path).Count() != stock.Length) return result;

        var releases = guide.Releases.ToDictionary(r => r.AniListId);
        var saved = group.Layout.Seasons.Where(s => !s.IsSpecials).ToDictionary(s => s.AniListId);
        var byPath = stock.ToDictionary(e => e.Path, StringComparer.Ordinal);
        var files = new Dictionary<Guid, (GuideRelease Release, NativeVideo Video)>();
        var specials = new List<(int Parent, WatchFile File)>();
        foreach (var season in group.Layout.Seasons)
        {
            if (!parents.TryGetValue(season.Number, out var parent)
                || !releases.TryGetValue(season.AniListId, out var release)
                || !NativeViewBuilder.HasProvider(parent, release.SourceProviderId ?? release.AniListId)) continue;
            foreach (var video in season.Videos)
            {
                if (!byPath.TryGetValue(video.TargetPath, out var item) || item.ParentId != parent.Id
                    || item.ParentIndexNumber != season.Number || item.IndexNumber != video.Number
                    || (item.IndexNumberEnd ?? item.IndexNumber) != (video.End ?? video.Number)
                    || item.PrimaryVersionId.HasValue) continue;
                if (season.IsSpecials)
                {
                    if (EpisodeAvailability.Playable(video))
                        specials.Add((season.AniListId, new WatchFile(video.Number, video.End ?? video.Number,
                            item.Id, item.Name, false, 0, null, video.SpecialAniListId)));
                }
                else if (video.SpecialAniListId is null) files.Add(item.Id, (release, video));
            }
        }

        var attached = new HashSet<int>();
        foreach (var (id, file) in UniqueSpecials(releases.Values, specials))
        {
            if (saved.ContainsKey(id)) continue;
            var video = group.Layout.Seasons.Where(s => s.IsSpecials).SelectMany(s => s.Videos)
                .Single(v => byPath.GetValueOrDefault(v.TargetPath)?.Id == file.Id);
            files.Add(file.Id, (releases[id], video));
            attached.Add(id);
        }

        // Reuse the two native paths. Explicit starts can enter the far side
        // of a gap. Do not slice the queue from the beginning of the series.
        var routed = NativePlaybackRoute.Eligible(group);
        var native = routed ? NativePlaybackRoute.Resolve(group, availability, stock, _ => default) : null;
        if (routed && native is null) return result;
        var gaps = routed ? null : new NativeEpisodeGaps(group, availability, stock, _ => true);
        var items = stock.ToDictionary(e => e.Id);
        var order = routed ? [] : NativeEpisodeGaps.Ordered(group, stock.Select(e => e.Id), items, true).ToArray();
        var positions = order.Select((key, index) => (key, index)).ToDictionary(p => p.key, p => p.index);
        Guid Following(Guid anchor)
        {
            if (native is not null) return native.Segment(anchor).SkipWhile(key => key != anchor).Skip(1).FirstOrDefault();
            return order.Skip(positions[anchor] + 1).FirstOrDefault(id => gaps!.Allows(items[anchor], items[id]));
        }

        bool Available(NativeVideo video) => byPath.TryGetValue(video.TargetPath, out var item)
            && files.ContainsKey(item.Id) && EpisodeAvailability.Playable(video);
        bool Visible(GuideRelease release) =>
            saved.TryGetValue(release.AniListId, out var season)
            && season.Videos.FirstOrDefault(v => v.Number == 1) is { } first && Available(first)
            || attached.Contains(release.AniListId) || visibleExtra(release);

        foreach (var (id, season) in saved)
        {
            if (only.HasValue && id != only || !releases.TryGetValue(id, out var current)
                || current.Optional || season.Videos.MaxBy(v => v.Number) is not { } last
                || !Available(last)) continue;
            var end = last.End ?? last.Number;
            var total = current.Episodes ?? (current.Format == ReleaseFormat.Movie ? 1 : (int?)null);
            if (total is null or > EpisodeAvailability.MaxEpisode || end > total
                || Enumerable.Range(end + 1, total.Value - end).Any(n => availability.Status(id, n) != "unmonitored")) continue;
            var following = Following(byPath[last.TargetPath].Id);
            GuideRelease? next = null;
            string? title = null;
            if (following != Guid.Empty)
            {
                if (!files.TryGetValue(following, out var target) || !Available(target.Video)
                    || target.Release.AniListId == id) continue;
                next = target.Release;
                title = names.Label(next);
                if (!attached.Contains(next.AniListId) && target.Video.Number > 1) title += $" · Episode {target.Video.Number}";
            }

            var upcoming = route.SkipWhile(r => r.AniListId != id).Skip(1).Where(r => !r.Optional);
            var expected = upcoming.FirstOrDefault(r => saved.ContainsKey(r.AniListId)
                || WatchRoute.Slots(r, [], availability).Any());
            string? missing = null;
            string? missingReason = null;
            string? waiting = null;
            string? guideTitle = null;
            if (expected is not null && next?.AniListId != expected.AniListId)
            {
                var name = names.Label(expected);
                void Gap(int number, string? status)
                {
                    if (status is "upcoming" or "pending" or "held" or "validating")
                        waiting = $"{name} · {EpisodeAvailability.Reason(status)}";
                    else if (status == "required") missing = $"{name} · Episode {number}";
                    else if (status is null && (expected.SourceProviderId is null || expected.Episodes is > 0
                        || expected.Format == ReleaseFormat.Movie)) missing = name;
                }
                if (!saved.TryGetValue(expected.AniListId, out var local))
                {
                    // A hidden attachment can be identified on the video
                    // alone. Its absence from this viewer's query is not a gap.
                    if (!HasAttachment(group, expected))
                    {
                        var reason = availability.AbsentReason(guide, expected);
                        if (reason is { Missing: false }) waiting = $"{reason.Label} · {name}";
                        else if (reason is not null)
                        {
                            missing = name;
                            missingReason = reason.Label;
                        }
                        else Gap(1, availability.Status(expected.AniListId, 1));
                    }
                }
                else if (parents.ContainsKey(local.Number))
                {
                    if (Visible(expected)) guideTitle = name;
                    else if (!local.Videos.Any(v => v.Number == 1)) Gap(1, availability.Status(expected.AniListId, 1));
                }
            }
            // An explicitly skipped release is informative, never a hold.
            if (missing is null && waiting is null && guideTitle is null && upcoming.FirstOrDefault() is { } skipped
                && skipped != expected && !HasAttachment(group, skipped)
                && availability.AbsentReason(guide, skipped) is { } reasonSkipped)
                waiting = $"{reasonSkipped.Label} · {names.Label(skipped)}";
            if (next is null && missing is null && waiting is null && guideTitle is null) continue;
            var optional = expected is null ? [] : Between(guide, current, expected)
                .Where(r => r != next && Visible(r)).Select(names.Label).ToArray();
            result[id] = new(title, optional, missing, next is { Optional: false } && !route.Contains(next), guideTitle, waiting,
                missingReason);
        }
        return result;
    }
}
