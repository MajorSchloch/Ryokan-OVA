using Jellyfin.Data.Enums;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Model.Dto;
using MediaBrowser.Model.Querying;
using Microsoft.AspNetCore.Mvc;
using Microsoft.AspNetCore.Mvc.Filters;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed class SeasonLabels(NativeLayoutState state, ILibraryManager library,
    ILogger<SeasonLabels> log) : IResultFilter
{
    public void OnResultExecuting(ResultExecutingContext context)
    {
        if (context.Result is not ObjectResult result) return;
        var shelf = context.RouteData.Values["action"]?.ToString() == "GetSeasons";
        IEnumerable<BaseItemDto> items = result.Value switch
        {
            QueryResult<BaseItemDto> list => list.Items,
            BaseItemDto { Type: BaseItemKind.Episode } episode => [episode],
            _ => []
        };
        if (!items.Any()) return;
        try
        {
            var groups = state.Registry().Groups.Where(g => g.Guide is not null).ToArray();
            if (groups.Length == 0) return;
            // Avoid a database lookup for each episode, or any lookup on an
            // unrelated shelf. Names alone never establish an identity.
            var known = groups.SelectMany(g => g.Layout.Seasons).Select(s => s.Title).ToHashSet();
            var candidates = items.Where(item => shelf
                    ? item.Type == BaseItemKind.Season && known.Contains(item.Name)
                    : item.Type == BaseItemKind.Episode && item.SeasonId.HasValue && known.Contains(item.SeasonName))
                .ToLookup(item => shelf ? item.Id : item.SeasonId!.Value);
            if (candidates.Count == 0) return;
            var seasons = library.GetItemList(new InternalItemsQuery
            {
                ItemIds = candidates.Select(c => c.Key).ToArray(), IncludeItemTypes = [BaseItemKind.Season]
            }).OfType<Season>();
            var labels = new Dictionary<string, ReleaseNames>();
            foreach (var season in seasons)
            {
                if (!NativeViewBuilder.IsBelow(season.Path, NativeLayoutState.LibraryPath)
                    || Path.GetDirectoryName(season.Path) is not { } path
                    || groups.SingleOrDefault(g => g.Layout.SeriesPath == path) is not { Guide: { } guide } group
                    || guide.FranchiseId != group.Layout.FranchiseId) continue;
                var saved = group.Layout.Seasons.SingleOrDefault(s => s.Number == season.IndexNumber
                    && s.Title == season.Name && s.Videos.Length > 0
                    && Path.GetDirectoryName(s.Videos[0].TargetPath) == season.Path);
                if (saved is null || Identify(guide, saved, season) is not { } release) continue;
                if (!labels.TryGetValue(path, out var names)) labels.Add(path, names = new ReleaseNames(guide));
                var label = names.Label(release);
                foreach (var item in candidates[season.Id])
                {
                    if (shelf && item.Name == saved.Title) item.Name = label;
                    else if (!shelf && item.SeasonName == saved.Title) item.SeasonName = label;
                }
            }
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or InvalidDataException
            or System.Text.Json.JsonException or ArgumentException or InvalidOperationException or KeyNotFoundException)
        {
            log.LogWarning(error, "Could not read the Ryokan season labels");
        }
    }

    private GuideRelease? Identify(FranchiseGuide guide, NativeSeason saved, Season season)
    {
        if (!saved.IsSpecials) return guide.Releases.SingleOrDefault(r => r.AniListId == saved.AniListId);
        // A shared specials shelf has no single release name. For a standalone
        // bonus require the same file identity as the guide and playback route.
        if (saved.Videos is not [var video] || library.FindByPath(video.TargetPath, false) is not Episode episode
            || episode.ParentId != season.Id || episode.IndexNumber != video.Number
            || (episode.IndexNumberEnd ?? video.Number) != (video.End ?? video.Number)) return null;
        var file = new WatchFile(video.Number, video.End ?? video.Number, episode.Id, episode.Name,
            false, 0, null, video.SpecialAniListId);
        var matches = guide.Releases.Where(r => FranchiseLibrary.MatchesSpecial(r, saved.AniListId, file)).ToArray();
        return matches.Length == 1 ? matches[0] : null;
    }

    public void OnResultExecuted(ResultExecutedContext context) { }
}
