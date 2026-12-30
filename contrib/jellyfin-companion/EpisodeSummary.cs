using System.Text.Json;
using Jellyfin.Data.Enums;
using Jellyfin.Database.Implementations.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Entities;

namespace Jellyfin.Plugin.RyokanCompanion;

internal sealed record PageOverview(GuideView? Guide, EpisodeSummary? Summary);
internal sealed record EpisodeSummary(int Available, int? Total, int Upcoming, CounterAiring? NextAiring,
    string? Label, int Releases = 1);

public sealed partial class FranchiseLibrary
{
    private EpisodeAvailabilityCache.SeasonHint? Hint(NativeSeason saved, GuideRelease release)
    {
        if (Path.GetDirectoryName(saved.SourceFolder) is not { } parent || release.Alias is not { } alias
            || Path.GetFileName(saved.SourceFolder) != alias) return null;
        try
        {
            var hint = state.Availability.CounterHint(parent, alias);
            return hint is not null && hint.SourceProviderId == release.SourceProviderId
                && (release.Episodes is null || release.Episodes == hint.Total) ? hint : null;
        }
        catch (Exception error) when (error is JsonException or IOException or InvalidDataException or UnauthorizedAccessException)
        {
            // The schedule is optional. A broken snapshot must not hide the guide.
            return null;
        }
    }

    internal PageOverview? GetOverview(Guid id, User user, bool playback)
    {
        var item = library.GetItemById(id);
        if (item is not (Series or Season) || !item.IsVisible(user)) return null;
        var series = item as Series ?? library.GetItemById<Series>(item.ParentId, user);
        if (series is null || !series.IsVisible(user)) return null;
        if (item is Series && NativeViewBuilder.IsBelow(series.Path, NativeLayoutState.LibraryPath))
        {
            var guide = BuildGuide(id, user, playback, out var summary, showOrder: playback);
            return guide is null ? null : new PageOverview(guide, summary);
        }
        if (!playback) return null;

        var season = item as Season;
        if (season is null)
        {
            // Only Ryokan's verified standalone series can have one local Season 1.
            if (Path.GetDirectoryName(series.Path) is not { } root
                || !library.GetVirtualFolders().Any(f => f.Name == Plugin.Instance.Configuration.LibraryName
                    && f.Locations.Contains(root, StringComparer.Ordinal))
                || state.Availability.CounterHint(root, Path.GetFileName(series.Path)) is null) return null;
            var seasons = library.GetItemList(new InternalItemsQuery(user)
            {
                ParentId = series.Id, IncludeItemTypes = [BaseItemKind.Season], IsVirtualItem = false
            }).OfType<Season>().Where(s => s.IndexNumber is > 0).ToArray();
            if (seasons is not [{ IndexNumber: 1 } standalone]) return null;
            season = standalone;
        }
        if (ReadSeason(series, season, user, playback: false) is not { } data || data.Spans.Count == 0) return null;
        var spans = data.Spans.Where(p => data.Playable(p.Value.File)).Select(p => (p.Key, p.Value.End));
        var label = data.Label is { } display ? $"Season {display.Number}" : null;
        return Summarize(spans, data.Total, data.Hint, label, data.Availability, data.ReleaseId) is { } details
            ? new PageOverview(null, details) : null;
    }

    // Reuse the guide's already visible, playable files. Missing seasons outside
    // the library, optional stories, movies and bonus shelves don't add episodes.
    private EpisodeSummary? SeriesSummary(NativeRegistration group, IReadOnlyList<GuideRelease> route,
        Dictionary<int, Season> visible, Dictionary<int, IReadOnlyList<WatchFile>> files, ReleaseNames names,
        Dictionary<string, Episode> episodes, EpisodeAvailability availability)
    {
        var parts = new List<EpisodeSummary>();
        foreach (var release in route.DistinctBy(r => r.AniListId))
        {
            if (release.Optional || release.SpecialSource is not null
                || release.Format is not (ReleaseFormat.Tv or ReleaseFormat.Ona or ReleaseFormat.Ova)
                || group.Layout.Seasons.SingleOrDefault(s => !s.IsSpecials && s.AniListId == release.AniListId) is not { } saved
                || !visible.TryGetValue(saved.Number, out var season)
                || !NativeViewBuilder.HasProvider(season, release.SourceProviderId ?? release.AniListId)
                || !files.TryGetValue(release.AniListId, out var present)
                || !saved.Videos.Any(v => episodes.ContainsKey(v.TargetPath))) continue;
            var hint = Hint(saved, release);
            var label = season.Name == saved.Title ? names.Title(release) : season.Name;
            var part = Summarize(present.Select(f => (f.Number, f.End)), release.Episodes ?? hint?.Total,
                hint, label, availability, release.AniListId);
            if (part is not null) parts.Add(part);
        }
        if (parts.Count == 0) return null;
        var next = parts.Where(p => p.NextAiring is not null).ToArray();
        // Never suggest a chronological winner from incomplete dates.
        var airing = next.Length == 1 ? next[0] : next.All(p => p.NextAiring?.At is not null)
            ? next.MinBy(p => p.NextAiring!.At) : null;
        return new EpisodeSummary(parts.Sum(p => p.Available),
            parts.All(p => p.Total.HasValue) ? parts.Sum(p => p.Total) : null,
            parts.Sum(p => p.Upcoming), airing?.NextAiring, parts.Count > 1 ? airing?.Label : null, parts.Count);
    }

    private static EpisodeSummary? Summarize(IEnumerable<(int First, int Last)> spans, int? total,
        EpisodeAvailabilityCache.SeasonHint? hint, string? label, EpisodeAvailability availability, int releaseId)
    {
        if (total is <= 1 or > EpisodeAvailability.MaxEpisode) return null;
        var available = 0;
        var last = 0;
        var upcoming = hint?.Upcoming?.ToHashSet() ?? [];
        foreach (var n in availability.Monitored(releaseId))
            if (n <= (total ?? EpisodeAvailability.MaxEpisode) && availability.Status(releaseId, n) == "upcoming")
                upcoming.Add(n);
        foreach (var span in spans.OrderBy(s => s.First))
        {
            if (span.First <= last || span.Last < span.First || span.Last > (total ?? EpisodeAvailability.MaxEpisode))
                return null;
            last = span.Last;
            available += span.Last - span.First + 1;
            for (var n = span.First; n <= span.Last; n++) upcoming.Remove(n);
        }
        if (available == 0 && total is null && upcoming.Count == 0) return null;
        var airing = CounterAiring.Read(hint?.NextAiring ?? default);
        return new EpisodeSummary(available, total, upcoming.Count,
            airing is not null && upcoming.Contains(airing.Episode) && hint?.Upcoming?.Contains(airing.Episode) == true
                ? airing : null, label);
    }
}
