using System.Globalization;
using System.Text.Json;
using System.Text.Json.Serialization;
using Jellyfin.Data.Enums;
using Jellyfin.Database.Implementations.Entities;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;

namespace Jellyfin.Plugin.RyokanCompanion;

internal sealed record CounterAiring(int Episode, long? At, string? Date)
{
    // A bad or expired display hint must never invalidate the episode count.
    internal static CounterAiring? Read(JsonElement value)
    {
        if (value.ValueKind != JsonValueKind.Object || !value.TryGetProperty("episode", out var number)
            || number.ValueKind != JsonValueKind.Number || !number.TryGetInt32(out var episode)) return null;
        var exact = value.TryGetProperty("at", out var at);
        if (exact == value.TryGetProperty("date", out var date)) return null;
        var now = DateTimeOffset.UtcNow;
        if (exact)
            return at.ValueKind == JsonValueKind.Number && at.TryGetInt64(out var seconds)
                && seconds > now.ToUnixTimeSeconds() && seconds <= DateTimeOffset.MaxValue.ToUnixTimeSeconds()
                ? new(episode, seconds, null) : null;
        return date.ValueKind == JsonValueKind.String
            && DateOnly.TryParseExact(date.GetString(), "yyyy-MM-dd", CultureInfo.InvariantCulture,
                DateTimeStyles.None, out var day) && day >= DateOnly.FromDateTime(now.UtcDateTime)
            ? new(episode, null, date.GetString()) : null;
    }
}

internal sealed record CounterRoute(string Title, string[] OptionalBefore);
internal sealed record SeasonLabel(string Series, int Slot, int Number);
internal sealed record EpisodeCounter(int First, int Last, int? Total, int Remaining, string? NextGap,
    int Available, int Upcoming, string? CompactSeriesName,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] int? NextPlayable,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] CounterAiring? NextAiring,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] CounterRoute? AfterSeason,
    [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] SeasonLabel? SeasonLabel);

public sealed partial class FranchiseLibrary
{
    // Use the same route as the franchise page, relative to the playing
    // release. A rewatch must not point at the viewer's saved resume item.
    private CounterRoute? AfterSeason(FranchiseGuide guide, NativeRegistration group, GuideRelease current,
        EpisodeAvailability availability, Series series, User user)
    {
        var saved = group.Layout.Seasons.Where(s => !s.IsSpecials).ToDictionary(s => s.AniListId);
        var releases = guide.Releases.ToDictionary(r => r.AniListId);
        var (route, _) = DisplayRoute(guide, saved.ToDictionary(p => p.Key, p => p.Value.Number), releases);
        var next = route.SkipWhile(r => r.AniListId != current.AniListId).Skip(1)
            .FirstOrDefault(r => !r.Optional && (saved.ContainsKey(r.AniListId)
                || WatchRoute.Slots(r, [], availability).Any()));
        // Never skip an unknown or hidden release to suggest a later one.
        if (next is null) return null;
        var seasons = library.GetItemList(new InternalItemsQuery(user)
        {
            ParentId = series.Id, IncludeItemTypes = [BaseItemKind.Season], IsVirtualItem = false
        }).OfType<Season>().Where(s => s.ParentId == series.Id && s.IndexNumber.HasValue)
            .ToDictionary(s => s.IndexNumber!.Value);
        Episode? Find(NativeSeason slot, NativeVideo video)
        {
            if (!seasons.TryGetValue(slot.Number, out var season)
                || !NativeViewBuilder.HasProvider(season, releases[slot.AniListId].SourceProviderId ?? slot.AniListId)
                || library.FindByPath(video.TargetPath, false) is not Episode episode
                || episode.ParentId != season.Id || episode.SeriesId != series.Id || episode.ParentIndexNumber != slot.Number
                || episode.IndexNumber != video.Number || (episode.IndexNumberEnd ?? video.Number) != (video.End ?? video.Number)
                || !episode.IsVisible(user) || !EpisodeAvailability.Playable(video)) return null;
            return episode;
        }
        HashSet<int> Attached()
        {
            var specials = new List<(int, WatchFile)>();
            foreach (var shelf in group.Layout.Seasons.Where(s => s.IsSpecials))
            foreach (var video in shelf.Videos)
            {
                if (Find(shelf, video) is not { } episode) continue;
                specials.Add((shelf.AniListId, new WatchFile(video.Number, video.End ?? video.Number, episode.Id,
                    episode.Name, false, 0, null, video.SpecialAniListId)));
            }
            return UniqueSpecials(releases.Values, specials).Select(match => match.AniListId).ToHashSet();
        }
        HashSet<int>? attached = null;
        bool Visible(GuideRelease release)
        {
            if (group.Features?.FirstOrDefault(f => f.ReleaseId == release.AniListId) is { } feature)
                return series.GetExtras(user).Any(item => item.Path == feature.ExtraPath) && File.Exists(feature.ExtraPath);
            if (!saved.TryGetValue(release.AniListId, out var slot))
                return (attached ??= Attached()).Contains(release.AniListId);
            return slot.Videos.FirstOrDefault(v => v.Number == 1) is { } first && Find(slot, first) is not null;
        }
        if (!Visible(next)) return null;
        var names = new ReleaseNames(guide);
        return new(names.Label(next), Between(guide, current, next).Where(Visible).Select(names.Label).ToArray());
    }

    // Both the player and the detail pages verify the viewer, folder and
    // episode spans before counting anything.
    private sealed record SeasonData(int ReleaseId, int? Total, EpisodeAvailability Availability,
        EpisodeAvailabilityCache.SeasonHint? Hint, string? Compact, CounterRoute? AfterSeason, SeasonLabel? Label,
        Dictionary<int, (int End, Episode File)> Spans, Func<Episode, bool> Playable);

    private SeasonData? ReadSeason(Series series, Season season, User user, bool playback)
    {
        if (season.ParentId != series.Id || season.IndexNumber is not > 0
            || !NativeViewBuilder.IsBelow(season.Path, series.Path)) return null;

        var group = state.Presentation().GetValueOrDefault(series.Path);
        var name = group?.Layout.LibraryName ?? Plugin.Instance.Configuration.LibraryName;
        var folder = library.GetVirtualFolders().SingleOrDefault(folder => folder.Name == name);
        if (folder is null || !Guid.TryParse(folder.ItemId, out var libraryId)
            || library.GetItemById(libraryId) is not Folder anime || !anime.IsVisible(user)) return null;

        int releaseId;
        int? total;
        EpisodeAvailability availability;
        EpisodeAvailabilityCache.SeasonHint? hint = null;
        string? compact = null;
        NativeSeason? saved = null;
        CounterRoute? afterSeason = null;
        SeasonLabel? label = null;
        if (group is not null)
        {
            var guide = group.Guide ?? ReadGuide();
            if (guide is null || (group.Guide is null && group.Layout.FranchiseId != guide.FranchiseId)
                || !NativeViewBuilder.IsBelow(series.Path, NativeLayoutState.LibraryPath)
                || !PresentationRegistry.IndexMatches(group, series.Id, library)) return null;
            saved = group.Layout.Seasons.SingleOrDefault(s => s.Number == season.IndexNumber);
            if (saved is null || saved.IsSpecials
                || guide.Releases.SingleOrDefault(r => r.AniListId == saved.AniListId) is not { } release
                || release.Format is not (ReleaseFormat.Tv or ReleaseFormat.Ona or ReleaseFormat.Ova)
                || release.SpecialSource is not null || release.Optional
                || !NativeViewBuilder.HasProvider(season, release.SourceProviderId ?? release.AniListId)) return null;
            releaseId = release.AniListId;
            total = release.Episodes;
            availability = state.Availability.Read(group);
            if (playback) afterSeason = AfterSeason(guide, group, release, availability, series, user);
            if (season.Name == saved.Title && new DisplaySeasons(guide).Number(release) is int number && number != saved.Number)
                label = new SeasonLabel(series.Name, saved.Number, number);
            if (Hint(saved, release) is { } currentHint)
            {
                hint = currentHint;
                total ??= hint.Total;
                // A movie or a bonus does not turn a single series into two
                // seasons. A later season alone can still occupy native slot 1.
                if (label is null && hint.SingleMainSeason && season.IndexNumber == 1
                    && release.Format is ReleaseFormat.Tv or ReleaseFormat.Ona
                    && release.Relation is ReleaseRelation.Main or ReleaseRelation.Prequel
                    && ReleaseNames.ExplicitSeason(guide.Title, release)?.Number is not > 1
                    && !guide.Releases.Any(r => r.AniListId != releaseId && r.SourceProviderId.HasValue
                        && !r.Optional && r.Format is ReleaseFormat.Tv or ReleaseFormat.Ona
                        && r.Relation is ReleaseRelation.Main or ReleaseRelation.Prequel or ReleaseRelation.Sequel))
                    compact = series.Name;
            }
        }
        else
        {
            // The folder and provider must both identify one Ryokan release.
            // Never apply anime counts to unrelated libraries or a grouped original.
            if (season.IndexNumber != 1 || Path.GetDirectoryName(series.Path) is not { } root
                || !folder.Locations.Contains(root, StringComparer.Ordinal)
                || state.Registry().Groups.Any(g => g.Layout.Seasons.Any(s => s.SourceFolder == series.Path))
                || state.Availability.CounterHint(root, Path.GetFileName(series.Path)) is not { } source
                || !NativeViewBuilder.HasProvider(series, source.SourceProviderId)) return null;
            hint = source;
            if (source.SingleMainSeason) compact = series.Name;
            releaseId = source.SourceProviderId;
            total = source.Total;
            // No registered file map to distinguish a gap from a hidden item.
            availability = EpisodeAvailability.Empty;
        }

        if (total is <= 1 or > EpisodeAvailability.MaxEpisode) return null;
        var files = library.GetItemList(new InternalItemsQuery(user)
        {
            ParentId = season.Id, IncludeItemTypes = [BaseItemKind.Episode], IsVirtualItem = false,
            GroupByPresentationUniqueKey = false
        }).OfType<Episode>().ToDictionary(e => e.Path, StringComparer.Ordinal);
        if (saved is not null) availability.Restrict(saved, true, files);
        var videos = saved?.Videos.ToDictionary(v => v.TargetPath, StringComparer.Ordinal);
        var spans = new Dictionary<int, (int End, Episode File)>();
        var previous = 0;
        foreach (var file in files.Values.OrderBy(e => e.IndexNumber))
        {
            if (file.SeriesId != series.Id || file.ParentId != season.Id || file.ParentIndexNumber != season.IndexNumber
                || file.IndexNumber is not int number || number <= previous
                || !NativeViewBuilder.IsBelow(file.Path, season.Path)) return null;
            var end = file.IndexNumberEnd ?? number;
            if (end < number || end > (total ?? EpisodeAvailability.MaxEpisode)) return null;
            if (videos is not null && (!videos.TryGetValue(file.Path, out var video) || video.Number != number
                || (video.End ?? number) != end || video.SpecialAniListId.HasValue)) return null;
            spans.Add(number, (end, file));
            previous = end;
        }

        bool Playable(Episode file) => videos is null
            ? new FileInfo(file.Path) is { Exists: true, Length: > 0 }
            : EpisodeAvailability.Playable(videos[file.Path]);

        return new SeasonData(releaseId, total, availability, hint, compact, afterSeason, label, spans, Playable);
    }

    // Count from the playing file, even on a rewatch. Do not query user history,
    // follow a queue into another release or treat the last download as a finale.
    internal EpisodeCounter? GetCounter(Guid itemId, User user)
    {
        if (library.GetItemById<Episode>(itemId, user) is not { IndexNumber: > 0, ParentIndexNumber: > 0 } item
            || library.GetItemById<Season>(item.ParentId, user) is not { } season
            || library.GetItemById<Series>(item.SeriesId, user) is not { } series
            || season.IndexNumber != item.ParentIndexNumber || !NativeViewBuilder.IsBelow(item.Path, season.Path)
            || ReadSeason(series, season, user, playback: true) is not { } data) return null;
        var (releaseId, total, availability, hint, compact, afterSeason, label, spans, playable) = data;
        var first = item.IndexNumber.Value;
        if (!spans.TryGetValue(first, out var current) || current.File.Id != itemId || !playable(current.File))
            return null;
        var last = current.End;
        var available = 0;
        var upcoming = 0;
        var scheduled = hint?.Upcoming?.ToHashSet();
        var airing = CounterAiring.Read(hint?.NextAiring ?? default);
        CounterAiring? nextAiring = null;
        int? nextPlayable = null;
        var through = total ?? Math.Max(Math.Max(spans.Values.Max(v => v.End), scheduled?.DefaultIfEmpty().Max() ?? 0),
            availability.Monitored(releaseId).DefaultIfEmpty().Max());
        string? gap = null;
        // Files past a gap still count as available, but never clear the
        // warning at the next required episode or change the playback queue.
        var next = true;
        var contiguous = true;
        for (var n = last + 1; n <= through; n++)
        {
            if (spans.TryGetValue(n, out var following) && playable(following.File))
            {
                if (total.HasValue || contiguous) available += following.End - n + 1;
                if (next) nextPlayable = n;
                next = false;
                n = following.End;
                continue;
            }
            var status = availability.Status(releaseId, n);
            var future = status == "upcoming" || scheduled?.Contains(n) == true;
            if (future)
            {
                upcoming++;
                if (airing?.Episode == n && scheduled?.Contains(n) == true) nextAiring = airing;
            }
            if (status == "unmonitored") continue;
            contiguous = false;
            if (!next) continue;
            next = false;
            gap = status switch
            {
                "pending" or "validating" => "pending",
                _ when future => "upcoming",
                "required" or "held" => "unavailable",
                _ => null
            };
        }
        if (!total.HasValue && available == 0 && upcoming == 0 && gap is null && compact is null
            && afterSeason is null && label is null)
            return null;
        return new EpisodeCounter(first, last, total, total - last ?? available, gap, available, upcoming, compact,
            nextPlayable, nextAiring, afterSeason, label);
    }
}
