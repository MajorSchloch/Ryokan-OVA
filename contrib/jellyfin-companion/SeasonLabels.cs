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
        var latest = action is "GetLatestMedia" or "GetLatestMediaLegacy";
        var cards = latest || action is "GetNextUp" or "GetResumeItems" or "GetResumeItemsLegacy";
        IEnumerable<BaseItemDto> items = result.Value switch
        {
            QueryResult<BaseItemDto> list => list.Items,
            IEnumerable<BaseItemDto> feed when latest => feed,
            BaseItemDto { Type: BaseItemKind.Episode } episode => [episode],
            _ => []
        };
        if (!items.Any()) return;
        try
        {
            var groups = state.Presentation().Values.Where(g => g.Guide is not null).ToArray();
            if (groups.Length == 0) return;
            // Avoid a database lookup for each episode, or any lookup on an
            // unrelated shelf. Names alone never establish an identity.
            var known = groups.SelectMany(g => g.Layout.Seasons).Select(s => s.Title).ToHashSet();
            // Recently Added can return a whole series, a season, or an episode.
            // Keep Jellyfin's choice, including the link target and child count.
            if (latest) known.UnionWith(groups.Select(g => g.Layout.Title));
            var candidates = items.Where(item => item.Type switch
                {
                    BaseItemKind.Series => latest && known.Contains(item.Name),
                    BaseItemKind.Season => (shelf || latest) && known.Contains(item.Name),
                    BaseItemKind.Episode => !shelf && item.SeasonId.HasValue && known.Contains(item.SeasonName),
                    _ => false
                })
                .ToLookup(item => item.Type == BaseItemKind.Episode ? item.SeasonId!.Value : item.Id);
            if (candidates.Count == 0) return;
            // Validate card identities in the same batch as their seasons. Never
            // add an episode lookup to a regular series page or playback queue.
            var ids = candidates.Select(c => c.Key);
            if (cards) ids = ids.Concat(candidates.SelectMany(c => c)
                .Where(i => i.Type == BaseItemKind.Episode).Select(i => i.Id));
            var indexed = library.GetItemList(new InternalItemsQuery
            {
                ItemIds = ids.Distinct().ToArray(),
                DtoOptions = PresentationRegistry.IdentityFields(),
                IncludeItemTypes = latest ? [BaseItemKind.Series, BaseItemKind.Season, BaseItemKind.Episode]
                    : cards ? [BaseItemKind.Season, BaseItemKind.Episode] : [BaseItemKind.Season]
            });
            var episodes = indexed.OfType<Episode>().ToDictionary(e => e.Id);
            var client = episodes.Count > 0 ? await authorization.GetAuthorizationInfo(context.HttpContext).ConfigureAwait(false) : null;
            foreach (var series in indexed.OfType<Series>())
            {
                if (!NativeViewBuilder.IsBelow(series.Path, NativeLayoutState.LibraryPath)
                    || groups.SingleOrDefault(g => g.Layout.SeriesPath == series.Path) is not { Guide: { } guide } group
                    || !UseLegacyCardTitle(group, guide)
                    || series.Name != group.Layout.Title) continue;
                foreach (var item in candidates[series.Id])
                    if (item.Type == BaseItemKind.Series && item.Name == series.Name && guide.Title.Length < series.Name.Length)
                        item.Name = guide.Title;
            }
            var labels = new Dictionary<string, ReleaseNames>();
            foreach (var season in indexed.OfType<Season>())
            {
                if (!NativeViewBuilder.IsBelow(season.Path, NativeLayoutState.LibraryPath)
                    || Path.GetDirectoryName(season.Path) is not { } path
                    || groups.SingleOrDefault(g => g.Layout.SeriesPath == path) is not { Guide: { } guide } group) continue;
                var saved = group.Layout.Seasons.SingleOrDefault(s => s.Number == season.IndexNumber
                    && s.Title == season.Name && s.Videos.Length > 0
                    && Path.GetDirectoryName(s.Videos[0].TargetPath) == season.Path);
                if (saved is null || Identify(guide, group.Layout, saved, season, library) is not { } release) continue;
                if (!saved.IsSpecials && !NativeViewBuilder.HasProvider(season, release.SourceProviderId ?? release.AniListId))
                    continue;
                if (!labels.TryGetValue(path, out var names)) labels.Add(path, names = new ReleaseNames(guide));
                var label = names.Label(release);
                foreach (var item in candidates[season.Id])
                {
                    if (item.Type == BaseItemKind.Season && item.Name == saved.Title)
                    {
                        if (latest && (item.SeriesId != season.ParentId || item.IndexNumber != saved.Number)) continue;
                        item.Name = label;
                        if (latest) LabelSeries(item, group, guide);
                    }
                    else if (item.Type == BaseItemKind.Episode && item.SeasonName == saved.Title)
                    {
                        item.SeasonName = label;
                        if (cards && episodes.TryGetValue(item.Id, out var episode) && Matches(item, episode, saved))
                        {
                            LabelSeries(item, group, guide);
                            LabelCard(item, saved, release, names, client?.Client == "Jellyfin Web");
                        }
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

    // Modern catalogs reconcile native names. A shorter guide title alone
    // must not bypass a lock or hide a local name on the home screen.
    private static bool UseLegacyCardTitle(NativeRegistration group, FranchiseGuide guide) =>
        guide.MetadataReleaseIds is null && guide.ReplacesMovieTitle is null && group.CorrectedTitle is null;

    private static void LabelSeries(BaseItemDto item, NativeRegistration group, FranchiseGuide guide)
    {
        if (UseLegacyCardTitle(group, guide) && item.SeriesName == group.Layout.Title && guide.Title.Length < group.Layout.Title.Length)
            item.SeriesName = guide.Title;
    }

    private static void LabelCard(BaseItemDto item, NativeSeason saved, GuideRelease release, ReleaseNames names, bool web)
    {
        // Only the read-only Web home cards use this display number. Never
        // renumber GetEpisodes, editor input, native clients or playback.
        if (web && names.Seasons.Number(release) is int number)
            item.ParentIndexNumber = number;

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

    internal static GuideRelease? Identify(FranchiseGuide guide, NativeLayout layout, NativeSeason saved,
        Season season, ILibraryManager library)
    {
        if (guide.FranchiseId != layout.FranchiseId && !NativeViewBuilder.HasProvider(season, saved.AniListId))
            return null;
        if (!saved.IsSpecials) return guide.Releases.SingleOrDefault(r => r.AniListId == saved.AniListId);
        // A shared specials shelf has no single release name. For a standalone
        // bonus require the same file identity as the guide and playback route.
        if (saved.Videos is not [var video] || library.FindByPath(video.TargetPath, false) is not Episode episode
            || episode.ParentId != season.Id || episode.ParentIndexNumber != saved.Number || episode.IndexNumber != video.Number
            || (episode.IndexNumberEnd ?? video.Number) != (video.End ?? video.Number)) return null;
        var file = new WatchFile(video.Number, video.End ?? video.Number, episode.Id, episode.Name,
            false, 0, null, video.SpecialAniListId);
        var matches = guide.Releases.Where(r => FranchiseLibrary.MatchesSpecial(r, saved.AniListId, file)).ToArray();
        if (matches is not [var matched]) return null;
        // Don't badge an attachment that is also represented by a regular
        // release or claimed by a second shelf.
        foreach (var other in layout.Seasons.Where(s => s != saved))
        {
            if (!other.IsSpecials && other.AniListId == matched.AniListId) return null;
            if (other.IsSpecials && other.Videos.Any(v => v.SpecialAniListId == matched.AniListId
                || (v.SpecialAniListId is null && matched.SpecialSource is { } source
                    && source.ParentId == other.AniListId && source.Episode == v.Number))) return null;
        }
        return matched;
    }
}
