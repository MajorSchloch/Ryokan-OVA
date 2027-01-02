using Jellyfin.Data.Enums;
using MediaBrowser.Controller.Dto;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Controller.Persistence;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

// Keep Jellyfin's selection of series (including home exclusions and cutoff),
// resume policy, sorting, counts and paging. Correct the per-series candidate
// before those steps, even if the last physical season had no successor.
internal sealed class NativeNextUp(INextUpService inner, IServiceProvider services,
    NativeLayoutState state, ILogger<NativeNextUp> log) : INextUpService
{
    internal static void Register(IServiceCollection services)
    {
        var original = services.LastOrDefault(s => !s.IsKeyedService && s.ServiceType == typeof(INextUpService));
        if (original?.ImplementationType is not { } implementation || original.Lifetime != ServiceLifetime.Singleton)
            return;
        services.Remove(original);
        services.AddSingleton<INextUpService>(provider => new NativeNextUp(
            (INextUpService)ActivatorUtilities.CreateInstance(provider, implementation), provider,
            provider.GetRequiredService<NativeLayoutState>(), provider.GetRequiredService<ILogger<NativeNextUp>>()));
    }

    public IReadOnlyList<string> GetNextUpSeriesKeys(InternalItemsQuery filter, DateTime dateCutoff) =>
        inner.GetNextUpSeriesKeys(filter, dateCutoff);

    public IReadOnlyDictionary<string, NextUpEpisodeBatchResult> GetNextUpEpisodesBatch(
        InternalItemsQuery filter, IReadOnlyList<string> seriesKeys, bool includeSpecials, bool includeWatchedForRewatching)
    {
        var stock = inner.GetNextUpEpisodesBatch(filter, seriesKeys, includeSpecials, includeWatchedForRewatching);
        if (stock.Count == 0 || filter.User is not { } user) return stock;
        var output = new Dictionary<string, NextUpEpisodeBatchResult>(stock);
        try
        {
            var groups = state.Presentation();
            if (groups.Count == 0) return stock;
            // ILibraryManager itself depends on INextUpService. Resolve only at
            // query time. A series-specific lookup can bypass Home's folder list.
            var library = services.GetRequiredService<ILibraryManager>();
            var candidates = new List<(string Key, Guid SeriesId, NativeRegistration Group, EpisodeAvailability Availability, bool Routed)>();
            foreach (var (key, row) in stock)
            {
                if ((row.LastWatched ?? row.NextUp) is not Episode episode
                    || !NativeViewBuilder.IsBelow(episode.Path, NativeLayoutState.LibraryPath)
                    || Path.GetDirectoryName(Path.GetDirectoryName(episode.Path)) is not { } path
                    || !groups.TryGetValue(path, out var group) || episode.SeriesId == Guid.Empty) continue;
                if (library.GetItemById<Series>(episode.SeriesId, user) is not { } series || series.Path != path)
                {
                    output.Remove(key);
                    continue;
                }
                var availability = state.Availability.Read(group);
                var routed = NativePlaybackRoute.Eligible(group);
                if ((routed || (availability.HasData && (row.NextUp is Episode || row.NextPlayedForRewatching is Episode)))
                    && PresentationRegistry.IndexMatches(group, episode.SeriesId, library))
                    candidates.Add((key, episode.SeriesId, group, availability, routed));
            }
            if (candidates.Count == 0) return output;

            // On the stock route first assume every episode except the
            // candidate is absent. If even that cannot put a monitored gap
            // between the two slots, loading more visible episodes cannot
            // introduce one. Still check the actual file before returning it.
            static bool NeedsIndex(NativeRegistration group, EpisodeAvailability availability,
                Episode? previous, Episode? next)
            {
                if (next is null || string.IsNullOrEmpty(next.Path)) return false;
                if (previous is null ? next is { ParentIndexNumber: 1, IndexNumber: 1 }
                    : previous.ParentIndexNumber == next.ParentIndexNumber
                        && next.IndexNumber == (previous.IndexNumberEnd ?? previous.IndexNumber) + 1)
                    return false;
                return !new NativeEpisodeGaps(group, availability, [next], _ => false).Allows(previous, next);
            }
            var scan = candidates.Where(c => c.Routed ||
                NeedsIndex(c.Group, c.Availability, stock[c.Key].LastWatched as Episode, stock[c.Key].NextUp as Episode) ||
                NeedsIndex(c.Group, c.Availability, stock[c.Key].LastWatchedForRewatching as Episode, stock[c.Key].NextPlayedForRewatching as Episode))
                .Select(c => c.SeriesId).ToHashSet();
            var routedIds = candidates.Where(c => c.Routed).Select(c => c.SeriesId).ToHashSet();
            IReadOnlyList<BaseItem> items = scan.Count == 0 ? [] : library.GetItemList(new InternalItemsQuery(user)
            {
                AncestorIds = scan.ToArray(),
                IncludeItemTypes = [BaseItemKind.Episode], IsVirtualItem = false,
                // Resolve order from slots and the viewer's batched history.
                // Only the final suggestions need the client's complete fields.
                DtoOptions = DtoOptions.StoredColumnsOnly
            });
            var progress = items.OfType<Episode>().Where(item => routedIds.Contains(item.SeriesId)).Cast<BaseItem>()
                .Concat(candidates.Where(c => !c.Routed && scan.Contains(c.SeriesId))
                    .SelectMany(c => new[] { stock[c.Key].NextUp, stock[c.Key].NextPlayedForRewatching })
                    .OfType<Episode>()).DistinctBy(item => item.Id).ToArray();
            var data = services.GetRequiredService<IUserDataManager>().GetUserDataBatch(progress, user);
            var episodes = items.OfType<Episode>().ToLookup(item => item.SeriesId);
            var choices = new List<(string Key, NativeRegistration Group, Episode? Next, Episode? Replay)>();
            foreach (var (key, seriesId, group, availability, routed) in candidates)
            {
                var visible = episodes[seriesId].ToArray();
                var row = stock[key];
                if ((routed && visible.Length == 0) || visible.Any(item => item.SeriesPresentationUniqueKey != key)
                    || (row.NextUp is Episode next && next.SeriesId != seriesId)) continue;
                NativePlaybackRoute? route;
                try
                {
                    if (!routed)
                    {
                        var gaps = scan.Contains(seriesId)
                            ? new NativeEpisodeGaps(group, availability, visible, _ => false) : null;
                        bool Blocked(Episode? previous, Episode? candidate)
                        {
                            if (candidate is null || candidate.SeriesId != seriesId) return false;
                            if (!EpisodeAvailability.Playable(group, candidate)) return true;
                            return gaps is not null && !gaps.Allows(previous, candidate)
                                && data.GetValueOrDefault(candidate.Id)?.PlaybackPositionTicks is not > 0;
                        }
                        var blockNext = Blocked(row.LastWatched as Episode, row.NextUp as Episode);
                        var blockReplay = Blocked(row.LastWatchedForRewatching as Episode, row.NextPlayedForRewatching as Episode);
                        if (blockNext || blockReplay)
                            output[key] = new NextUpEpisodeBatchResult
                            {
                                LastWatched = row.LastWatched,
                                NextUp = blockNext ? null : row.NextUp,
                                LastWatchedForRewatching = row.LastWatchedForRewatching,
                                NextPlayedForRewatching = blockReplay ? null : row.NextPlayedForRewatching
                            };
                        continue;
                    }
                    route = NativePlaybackRoute.Resolve(group, availability, visible, item =>
                    {
                        var info = data.GetValueOrDefault(item.Id);
                        return (info?.Played == true, info?.PlaybackPositionTicks ?? 0, info?.LastPlayedDate);
                    }, RouteCheck.NextUp);
                }
                catch (Exception error) when (error is InvalidDataException or ArgumentException or KeyNotFoundException)
                {
                    log.LogWarning(error, "Could not read the Ryokan watch route for {SeriesId}", seriesId);
                    continue;
                }
                if (route is null) continue;
                var target = route.Next;
                var rewatch = row.LastWatchedForRewatching?.Id;
                var replay = rewatch.HasValue ? route.Segment(rewatch).SkipWhile(id => id != rewatch)
                    .Skip(1).FirstOrDefault(id => data.GetValueOrDefault(id)?.Played == true) : Guid.Empty;
                // Never expose a partial item or fall back across a gap if
                // the viewer loses access or an import changes the selection.
                output[key] = new NextUpEpisodeBatchResult
                {
                    LastWatched = row.LastWatched,
                    LastWatchedForRewatching = row.LastWatchedForRewatching
                };
                choices.Add((key, group, visible.FirstOrDefault(e => e.Id == target),
                    visible.FirstOrDefault(e => e.Id == replay)));
            }

            var ids = choices.SelectMany(c => new[] { c.Next, c.Replay }).OfType<Episode>()
                .Select(e => e.Id).Distinct().ToArray();
            if (ids.Length == 0) return output;
            var selected = library.GetItemList(new InternalItemsQuery(user)
            {
                ItemIds = ids, IncludeItemTypes = [BaseItemKind.Episode], IsVirtualItem = false,
                DtoOptions = filter.DtoOptions
            }).OfType<Episode>().ToDictionary(e => e.Id);
            foreach (var (key, group, next, replay) in choices)
            {
                Episode? Playable(Episode? slot) =>
                    slot is not null && selected.TryGetValue(slot.Id, out var item)
                    && item.SeriesId == slot.SeriesId && item.SeriesPresentationUniqueKey == key
                    && item.Path == slot.Path && item.ParentIndexNumber == slot.ParentIndexNumber
                    && item.IndexNumber == slot.IndexNumber && item.IndexNumberEnd == slot.IndexNumberEnd
                    && !item.PrimaryVersionId.HasValue && EpisodeAvailability.Playable(group, item) ? item : null;
                output[key] = new NextUpEpisodeBatchResult
                {
                    LastWatched = stock[key].LastWatched,
                    NextUp = Playable(next),
                    LastWatchedForRewatching = stock[key].LastWatchedForRewatching,
                    NextPlayedForRewatching = Playable(replay)
                };
            }
            return output;
        }
        catch (Exception error)
        {
            log.LogWarning(error, "Could not apply Ryokan watch routes to Next Up");
            return output;
        }
    }
}
