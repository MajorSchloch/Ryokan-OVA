using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Model.Dto;
using MediaBrowser.Model.Querying;
using Microsoft.AspNetCore.Mvc;
using Microsoft.AspNetCore.Mvc.ApplicationModels;
using Microsoft.AspNetCore.Mvc.Filters;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

// The editor saves item.Name from GetItem. Only home card responses
// can shorten Name or SeriesName.
internal sealed class SeasonDisplayConvention : IApplicationModelConvention
{
    public void Apply(ApplicationModel application)
    {
        foreach (var controller in application.Controllers)
        foreach (var action in controller.Actions)
        {
            if (controller.ControllerName == "UserLibrary"
                && action.ActionName is "GetItem" or "GetItemLegacy" or "GetLatestMedia" or "GetLatestMediaLegacy")
                action.Filters.Add(new TypeFilterAttribute(typeof(SeasonLabels)));
            if (controller.ControllerName == "Items" && action.ActionName is "GetResumeItems" or "GetResumeItemsLegacy")
                action.Filters.Add(new TypeFilterAttribute(typeof(SeasonLabels)));
            if (controller.ControllerName != "TvShows") continue;
            if (action.ActionName is "GetEpisodes" or "GetNextUp" or "GetSeasons")
                action.Filters.Add(new TypeFilterAttribute(typeof(SeasonLabels)));
            if (action.ActionName == "GetSeasons")
                action.Filters.Add(new TypeFilterAttribute(typeof(SeasonDisplayOrder)));
            if (action.ActionName == "GetEpisodes")
                action.Filters.Add(new TypeFilterAttribute(typeof(NativeEpisodeQueue)));
        }
    }
}

// Sort the stock season shelf after Jellyfin has checked visibility. Physical season
// slots also identify episodes and playback records, so they stay stable on late imports.
public sealed class SeasonDisplayOrder(NativeLayoutState state, ILibraryManager library,
    ILogger<SeasonDisplayOrder> log) : IResultFilter
{
    public void OnResultExecuting(ResultExecutingContext context)
    {
        var query = context.HttpContext.Request.Query;
        if (context.Result is not ObjectResult { Value: QueryResult<BaseItemDto> result }
            || result.Items.Count < 2 || result.StartIndex > 0
            || query.ContainsKey("adjacentTo") || query.ContainsKey("sortBy") || query.ContainsKey("sortOrder")
            || query.ContainsKey("startIndex") || query.ContainsKey("limit")
            || !Guid.TryParse(context.RouteData.Values["seriesId"]?.ToString(), out var id)
            || library.GetItemById(id) is not Series series
            || !NativeViewBuilder.IsBelow(series.Path, NativeLayoutState.LibraryPath)) return;
        try
        {
            if (state.Presentation().GetValueOrDefault(series.Path) is not { } group
                || !PresentationRegistry.IndexMatches(group, id, library)) return;
            if (Order(group, result.Items, item => item.IndexNumber) is { } ordered) result.Items = ordered;
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or InvalidDataException or System.Text.Json.JsonException or ArgumentException or InvalidOperationException)
        {
            log.LogWarning(error, "Could not read the Ryokan season display order for {SeriesId}", id);
        }
    }

    public void OnResultExecuted(ResultExecutedContext context) { }

    internal static T[]? Order<T>(NativeRegistration group, IEnumerable<T> items, Func<T, int?> slot)
    {
        if (group.Guide?.ReleaseOrder is not { } order) return null;
        if (GuideSequence.Recovered(group) is { } route)
            order = route.Select(r => r.AniListId).ToArray();
        else if (!NativePlaybackRoute.HasOrder(group)) return null;
        var ranks = order.Select((releaseId, index) => (releaseId, index)).ToDictionary(pair => pair.releaseId, pair => pair.index);
        var bySlot = group.Layout.Seasons.ToDictionary(season => season.Number);
        if (items.Any(item => slot(item) is not int number || !bySlot.TryGetValue(number, out var season)
            || !ranks.ContainsKey(season.AniListId))) return null;
        return items.OrderBy(item => ranks[bySlot[slot(item)!.Value].AniListId])
            .ThenBy(item => bySlot[slot(item)!.Value].IsSpecials).ToArray();
    }
}
