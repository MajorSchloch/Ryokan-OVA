using System.Xml;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Model.Entities;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    private async Task RefreshFranchiseMetadata(FranchiseCatalog catalog, string root, HashSet<string> scope,
        SyncPass pass, CancellationToken token)
    {
        foreach (var group in state.Presentation().Values)
        {
            token.ThrowIfCancellationRequested();
            if (ScanRunning()) return;
            var layout = group.Layout;
            if (group.Guide is not { } guide || !InScope(guide, scope)
                || pass.DeferredMaintenance.Contains(guide.FranchiseId)
                || pass.Findings.Keys.Any(key => key.Id == guide.FranchiseId)
                || !catalog.Franchises.Any(g => g.FranchiseId == guide.FranchiseId && SameGuide(g, guide))
                || !NativeViewBuilder.IsBelow(layout.SeriesPath, NativeLayoutState.LibraryPath)
                || guide.Releases.Single(r => r.AniListId == guide.Owner) is not { Alias: { } alias }
                || layout.Seasons.Where(s => !s.IsSpecials && s.AniListId == guide.Owner).ToArray() is not [var owner]
                || owner.SourceFolder != Path.Combine(root, alias)
                || owner.Videos.Length == 0 || group.Features?.Any(f => f.ReleaseId == guide.Owner) == true) continue;

            try
            {
                var seasonPath = Path.GetDirectoryName(owner.Videos[0].TargetPath);
                if (seasonPath is null || new DirectoryInfo(layout.SeriesPath).LinkTarget is not null || PlayingSeries(layout)
                    || library.FindByPath(layout.SeriesPath, true) is not Series series || series.Path != layout.SeriesPath
                    || series.IsLocked || series.LockedFields.Length != 0
                    || series.Name != (group.CorrectedTitle ?? layout.Title)
                    || series.GetProviderId("RyokanFranchise") != layout.FranchiseId
                    || library.FindByPath(seasonPath, true) is not Season season || season.Path != seasonPath
                    || !PresentationRegistry.IndexMatches(group, series.Id, library)
                    || season.ParentId != series.Id || season.IndexNumber != owner.Number
                    || !NativeViewBuilder.HasProvider(season, guide.Owner)
                    || FranchiseMetadata.Read(guide, owner.SourceFolder) is not { } metadata) continue;

                var path = Path.Combine(layout.SeriesPath, "tvshow.nfo");
                if (ReadTitleFile(path) is not { } text || FranchiseMetadata.Parse(text) is not { } nfo
                    || !FranchiseMetadata.Owned(nfo, layout.FranchiseId)
                    || nfo.Elements("title").SingleOrDefault()?.Value != series.Name
                    || nfo.Elements("uniqueid").Any(e => (string?)e.Attribute("type") != "RyokanFranchise"
                        && ((string?)e.Attribute("type") != metadata.Provider || e.Value != metadata.Value))) continue;

                // Commit the sidecar first. If Jellyfin stops before the item update,
                // the next check can still finish it without another library scan.
                if (metadata.Apply(nfo) && !ReplaceGeneratedFile(path, text, nfo.ToString())) continue;
                if (ScanRunning() || PlayingSeries(layout)) continue;
                await ApplyOwner(series, season, owner, metadata, token).ConfigureAwait(false);
            }
            catch (Exception error) when (error is IOException or UnauthorizedAccessException or XmlException
                or InvalidDataException or InvalidOperationException or ArgumentException)
            {
                log.LogWarning(error, "Could not apply main release metadata for {Id}. Will retry.", guide.FranchiseId);
            }
        }
    }

    private static async Task ApplyOwner(Series series, Season season, NativeSeason owner, FranchiseMetadata metadata,
        CancellationToken token)
    {
        var oldId = series.GetProviderId(metadata.Provider);
        var mismatch = oldId is not null && oldId != metadata.Value;
        var first = oldId != metadata.Value;
        var images = FranchiseArtwork.Supply(series.Path, owner.SourceFolder, season, series);
        var title = first || string.IsNullOrWhiteSpace(series.OriginalTitle)
            ? metadata.OriginalTitle ?? (mismatch ? null : series.OriginalTitle) : series.OriginalTitle;
        var plot = first || string.IsNullOrWhiteSpace(series.Overview)
            ? metadata.Plot ?? season.Overview ?? series.Overview : series.Overview;
        var year = first ? metadata.Year ?? (mismatch ? null : series.ProductionYear) : series.ProductionYear ?? metadata.Year;
        var rating = first ? metadata.Rating ?? (mismatch ? null : series.CommunityRating) : series.CommunityRating ?? metadata.Rating;
        var genres = metadata.UseGenres(series.Genres, first) ? metadata.Genres : series.Genres;
        if (!first && images.Count == 0 && series.OriginalTitle == title && series.Overview == plot
            && series.ProductionYear == year && series.CommunityRating == rating && series.Genres == genres) return;
        var previous = (series.OriginalTitle, series.Overview, series.Genres, series.ProductionYear, series.CommunityRating,
            series.PremiereDate, series.EndDate, series.ImageInfos, series.ProviderIds);
        var update = ItemUpdateType.MetadataImport;
        try
        {
            if (first)
                series.ProviderIds = new Dictionary<string, string>(series.ProviderIds, StringComparer.OrdinalIgnoreCase)
                    { [metadata.Provider] = metadata.Value };
            (series.OriginalTitle, series.Overview, series.Genres, series.ProductionYear, series.CommunityRating) =
                (title, plot, genres, year, rating);
            if (mismatch) (series.PremiereDate, series.EndDate) = (null, null);
            if (images.Count > 0)
            {
                series.ImageInfos = [.. series.ImageInfos, .. images];
                update |= ItemUpdateType.ImageUpdate;
            }
            await series.UpdateToRepositoryAsync(update, token).ConfigureAwait(false);
        }
        catch
        {
            (series.OriginalTitle, series.Overview, series.Genres, series.ProductionYear, series.CommunityRating,
                series.PremiereDate, series.EndDate, series.ImageInfos, series.ProviderIds) = previous;
            throw;
        }
    }
}
