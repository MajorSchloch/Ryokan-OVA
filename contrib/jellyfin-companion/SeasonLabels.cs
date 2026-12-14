using Jellyfin.Data.Enums;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Controller.Net;
using MediaBrowser.Model.Dto;
using MediaBrowser.Model.Querying;
using Microsoft.AspNetCore.Mvc;
using Microsoft.AspNetCore.Mvc.Filters;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed class SeasonLabels(NativeLayoutState state, ILibraryManager library, IAuthorizationContext authorization,
    ILogger<SeasonLabels> log) : IAsyncResultFilter
{
    public async Task OnResultExecutionAsync(ResultExecutingContext context, ResultExecutionDelegate next)
    {
        await ApplyLabels(context).ConfigureAwait(false);
        await next().ConfigureAwait(false);
    }

    private async Task ApplyLabels(ResultExecutingContext context)
    {
        if (context.Result is not ObjectResult result) return;
        var action = context.RouteData.Values["action"]?.ToString();
        var shelf = action == "GetSeasons";
        var cards = action is "GetNextUp" or "GetResumeItems" or "GetResumeItemsLegacy";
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
            // Validate card identities in the same batch as their seasons. Never
            // add an episode lookup to a regular series page or playback queue.
            var ids = candidates.Select(c => c.Key);
            if (cards) ids = ids.Concat(candidates.SelectMany(c => c).Select(i => i.Id));
            var indexed = library.GetItemList(new InternalItemsQuery
            {
                ItemIds = ids.Distinct().ToArray(),
                IncludeItemTypes = cards ? [BaseItemKind.Season, BaseItemKind.Episode] : [BaseItemKind.Season]
            });
            var episodes = indexed.OfType<Episode>().ToDictionary(e => e.Id);
            var client = cards ? await authorization.GetAuthorizationInfo(context.HttpContext).ConfigureAwait(false) : null;
            var labels = new Dictionary<string, ReleaseNames>();
            foreach (var season in indexed.OfType<Season>())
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
                    else if (!shelf && item.SeasonName == saved.Title)
                    {
                        item.SeasonName = label;
                        if (cards && episodes.TryGetValue(item.Id, out var episode) && Matches(item, episode, saved))
                            LabelCard(item, group.Layout.Title, guide.Title, saved, release, names, client?.Client == "Jellyfin Web");
                    }
                }
            }
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or InvalidDataException
            or System.Text.Json.JsonException or ArgumentException or InvalidOperationException or KeyNotFoundException)
        {
            log.LogWarning(error, "Could not read the Ryokan season labels");
        }
    }

    private static bool Matches(BaseItemDto item, Episode episode, NativeSeason saved) =>
        episode.ParentId == item.SeasonId && episode.SeriesId == item.SeriesId && item.ParentIndexNumber == saved.Number
        && item.IndexNumber == episode.IndexNumber && item.IndexNumberEnd == episode.IndexNumberEnd
        && saved.Videos.Any(v => v.TargetPath == episode.Path && v.Number == episode.IndexNumber
            && (v.End ?? v.Number) == (episode.IndexNumberEnd ?? episode.IndexNumber));

    private static void LabelCard(BaseItemDto item, string storedTitle, string guideTitle, NativeSeason saved,
        GuideRelease release, ReleaseNames names, bool web)
    {
        // Use the same franchise heading for regular episodes and standalone releases.
        if (item.SeriesName == storedTitle && guideTitle.Length < storedTitle.Length)
            item.SeriesName = guideTitle;

        // A single file on disk could just be the first part of a longer release.
        // Require independent confirmation from the guide and preserve distinct episode titles.
        if (release is not { Episodes: 1, Format: ReleaseFormat.Movie or ReleaseFormat.Ova or ReleaseFormat.Special or ReleaseFormat.Ona }
            || saved.Videos.Length != 1 || item.IndexNumber != 1 || item.IndexNumberEnd is > 1
            || (item.Name != release.Title && item.Name != names.Title(release) && item.Name != saved.Title)) return;
        item.Name = item.SeasonName;
        // Web builds its Sx:Ey prefix from these optional card fields. Other
        // clients may rely on the numbers even for movies represented as episodes.
        if (web)
            item.ParentIndexNumber = item.IndexNumber = item.IndexNumberEnd = null;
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
}
