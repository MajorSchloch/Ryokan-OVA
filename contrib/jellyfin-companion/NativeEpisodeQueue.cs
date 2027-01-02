using MediaBrowser.Controller.Dto;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Model.Dto;
using MediaBrowser.Model.Querying;
using Microsoft.AspNetCore.Mvc;
using Microsoft.AspNetCore.Mvc.Filters;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed class NativeEpisodeQueue(NativeLayoutState state, ILibraryManager library,
    ILogger<NativeEpisodeQueue> log) : IAsyncActionFilter
{
    public async Task OnActionExecutionAsync(ActionExecutingContext context, ActionExecutionDelegate next)
    {
        var args = context.ActionArguments;
        var query = context.HttpContext.Request.Query;
        object? Arg(string key) => args.TryGetValue(key, out var value) ? value : null;
        var start = Arg("startItemId") as Guid?;
        var adjacent = Arg("adjacentTo") as Guid?;
        var sort = query["sortBy"].ToString();
        var playAll = sort.Equals("SortName", StringComparison.OrdinalIgnoreCase) && Arg("isMissing") is false;
        var seasonOnly = Arg("seasonId") is not null || Arg("season") is not null;
        if (Arg("isMissing") is true
            || query.ContainsKey("sortOrder") || (sort.Length > 0 && !sort.Equals("SortName", StringComparison.OrdinalIgnoreCase))
            || (start is null && adjacent is null && !playAll) || (start.HasValue && adjacent.HasValue)
            || adjacent == Guid.Empty || start == Guid.Empty
            || Arg("seriesId") is not Guid seriesId || library.GetItemById(seriesId) is not Series series
            || !NativeViewBuilder.IsBelow(series.Path, NativeLayoutState.LibraryPath))
        {
            await next();
            return;
        }

        NativeRegistration? group;
        var availability = EpisodeAvailability.Empty;
        var routed = false;
        try
        {
            group = state.Presentation().GetValueOrDefault(series.Path);
            if (group is not null)
            {
                availability = state.Availability.Read(group);
                routed = !seasonOnly && NativePlaybackRoute.Eligible(group);
                if ((!routed && !availability.HasData && (seasonOnly || !NativeEpisodeGaps.Aligned(group)))
                    || !PresentationRegistry.IndexMatches(group, seriesId, library))
                    group = null;
            }
        }
        catch (Exception error)
        {
            log.LogWarning(error, "Could not read the Ryokan episode route for {SeriesId}", seriesId);
            group = null;
        }
        if (group is null)
        {
            await next();
            return;
        }

        // Let the stock action authorize the viewer, filter missing items and
        // build exactly the fields requested. Move only the windowing step.
        var offset = Arg("startIndex") as int?;
        var limit = Arg("limit") as int?;
        args["startItemId"] = args["adjacentTo"] = args["startIndex"] = args["limit"] = null;
        var executed = await next();
        if (executed.Result is not ObjectResult { Value: QueryResult<BaseItemDto> result }
            || result.Items.Count == 0) return;

        if (start.HasValue) start = library.GetItemById<Video>(start.Value)?.PrimaryVersionId ?? start;
        var anchor = start ?? adjacent;
        var items = result.Items.ToArray();
        try
        {
            var episodes = library.GetItemList(new InternalItemsQuery
            {
                ItemIds = items.Select(item => item.Id).ToArray(),
                DtoOptions = DtoOptions.StoredColumnsOnly
            }).OfType<Episode>().ToArray();
            if (episodes.Length == items.Length && episodes.All(item => item.SeriesId == seriesId))
            {
                if (routed && NativePlaybackRoute.Resolve(group, availability, episodes, _ => default) is { } route)
                {
                    var byId = items.ToDictionary(item => item.Id);
                    items = route.Segment(anchor).Select(id => byId[id]).ToArray();
                }
                else if (!routed || availability.HasData)
                {
                    var byId = items.ToDictionary(item => item.Id);
                    var gaps = new NativeEpisodeGaps(group, availability, episodes, _ => true,
                        seasonOnly ? episodes[0].ParentIndexNumber : null);
                    items = gaps.Queue(group, items.Select(item => item.Id), episodes.ToDictionary(e => e.Id), anchor, !seasonOnly)
                        .Select(id => byId[id]).ToArray();
                }
            }
        }
        catch (Exception error)
        {
            log.LogWarning(error, "Could not order the Ryokan episode queue for {SeriesId}", seriesId);
        }

        if (start.HasValue)
        {
            items = items.SkipWhile(item => item.Id != start).ToArray();
        }
        if (adjacent.HasValue && adjacent != Guid.Empty)
        {
            var index = Array.FindIndex(items, item => item.Id == adjacent);
            items = index < 0 ? [] : items.Skip(Math.Max(0, index - 1)).Take(index == 0 ? 2 : 3).ToArray();
        }
        result.TotalRecordCount = items.Length;
        result.StartIndex = offset ?? 0;
        result.Items = items.Skip(offset ?? 0).Take(limit ?? items.Length).ToArray();
    }
}
