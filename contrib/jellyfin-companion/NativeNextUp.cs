using Jellyfin.Data.Enums;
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
            var candidates = new List<(string Key, Guid SeriesId, NativeRegistration Group)>();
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
                if (NativePlaybackRoute.Eligible(group) && PresentationRegistry.IndexMatches(group, episode.SeriesId, library))
                    candidates.Add((key, episode.SeriesId, group));
            }
            if (candidates.Count == 0) return output;

            // Batch the episode and progress reads across all affected series.
            var items = library.GetItemList(new InternalItemsQuery(user)
            {
                AncestorIds = candidates.Select(c => c.SeriesId).Distinct().ToArray(),
                IncludeItemTypes = [BaseItemKind.Episode], IsVirtualItem = false,
                DtoOptions = filter.DtoOptions
            });
            var data = services.GetRequiredService<IUserDataManager>().GetUserDataBatch(items, user);
            var episodes = items.OfType<Episode>().ToLookup(item => item.SeriesId);
            foreach (var (key, seriesId, group) in candidates)
            {
                var visible = episodes[seriesId].ToArray();
                var row = stock[key];
                if (visible.Length == 0 || visible.Any(item => item.SeriesPresentationUniqueKey != key)
                    || (row.NextUp is Episode next && next.SeriesId != seriesId)) continue;
                NativePlaybackRoute? route;
                try
                {
                    route = NativePlaybackRoute.Resolve(group, visible, item =>
                    {
                        var info = data.GetValueOrDefault(item.Id);
                        return (info?.Played == true, info?.PlaybackPositionTicks ?? 0, info?.LastPlayedDate);
                    });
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
                output[key] = new NextUpEpisodeBatchResult
                {
                    LastWatched = row.LastWatched,
                    NextUp = visible.FirstOrDefault(item => item.Id == target),
                    LastWatchedForRewatching = row.LastWatchedForRewatching,
                    NextPlayedForRewatching = visible.FirstOrDefault(item => item.Id == replay)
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
