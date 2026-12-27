using System.Globalization;
using System.Xml;
using System.Xml.Linq;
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
                || guide.MetadataSeason(layout.Seasons) is not { } owner
                || guide.Releases.Single(r => r.AniListId == owner.AniListId) is not { Alias: { } alias }
                || owner.SourceFolder != Path.Combine(root, alias)
                || group.Features?.Any(f => f.ReleaseId == owner.AniListId) == true) continue;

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
                    || !NativeViewBuilder.HasProvider(season, owner.AniListId)
                    || FranchiseMetadata.Read(guide, owner.AniListId, owner.SourceFolder) is not { } metadata) continue;

                var path = Path.Combine(layout.SeriesPath, "tvshow.nfo");
                if (ReadTitleFile(path) is not { } text || FranchiseMetadata.Parse(text) is not { } nfo
                    || !FranchiseMetadata.Owned(nfo, layout.FranchiseId)
                    || nfo.Elements("title").SingleOrDefault()?.Value != series.Name) continue;

                // A verified season can supply its own synopsis. Retain existing
                // genres on sparse releases only where both local records agree.
                var genres = nfo.Elements("genre").Select(e => e.Value).SequenceEqual(series.Genres)
                    ? series.Genres : [];
                metadata = metadata.WithLocalDetails(season.Overview, genres);
                if (!PrepareMetadataSource(nfo, guide, layout, series, owner.AniListId, metadata, root, out var previous)) continue;

                // Commit the sidecar first. If Jellyfin stops before the item update,
                // the next check can still finish it without another library scan.
                if (metadata.Apply(nfo, previous) && !ReplaceGeneratedFile(path, text, nfo.ToString())) continue;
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

    private bool PrepareMetadataSource(XElement nfo, FranchiseGuide guide, NativeLayout layout, Series series,
        int sourceId, FranchiseMetadata metadata, string root, out string? previousStamp)
    {
        previousStamp = null;
        var binding = nfo.Elements("uniqueid").SingleOrDefault(e => (string?)e.Attribute("type") != "RyokanFranchise");
        var current = series.GetProviderId(metadata.Provider);
        if (binding is null)
        {
            if (current is null || current == metadata.Value) return true;
            if (sourceId != guide.Owner) return false;
            // Legacy unbound groups can have an unrelated automatic provider
            // match. Save the exact indexed state before committing the NFO.
            previousStamp = FranchiseMetadata.Indexed(series, metadata.Provider, current).Stamp();
            return true;
        }
        if ((string?)binding.Attribute("type") != metadata.Provider) return false;
        if (binding.Value == metadata.Value && (current is null || current == metadata.Value)) return true;

        // A newly available earlier season may replace only Companion's own
        // verified previous binding. A different live provider is an edit,
        // unless we stopped between committing this sidecar and the DB write.
        if (current is null) return false;
        var indexed = FranchiseMetadata.Indexed(series, metadata.Provider, current);
        previousStamp = indexed.Stamp();
        if (binding.Value == metadata.Value)
            return (string?)binding.Attribute("ryokanPrevious") == previousStamp
                && (string?)binding.Attribute("ryokanSource") == metadata.Stamp() && metadata.Matches(nfo);
        if (guide.MetadataReleaseIds is null || current != binding.Value
            || !int.TryParse(current, NumberStyles.None, CultureInfo.InvariantCulture, out var number) || number == 0)
            return false;
        var previousId = metadata.Provider == "MyAnimeList" ? -number : number;
        if (guide.Releases.SingleOrDefault(r => r.AniListId == previousId) is not { Alias: { } alias }
            || layout.Seasons.Where(s => s.AniListId == previousId && !s.IsSpecials).ToArray() is not [var previous]
            || previous.Videos.Length == 0 || previous.SourceFolder != Path.Combine(root, alias)
            || library.FindByPath(Path.GetDirectoryName(previous.Videos[0].TargetPath)!, true) is not Season season
            || season.ParentId != series.Id || season.IndexNumber != previous.Number
            || !NativeViewBuilder.HasProvider(season, previousId)
            || FranchiseMetadata.Read(guide, previousId, previous.SourceFolder) is not { } old) return false;
        // Before 0.16.1 only the catalog owner could generate this metadata.
        if ((binding.Attribute("ryokanSource") is { } stamp ? stamp.Value != previousStamp
                : previousId != guide.Owner || old.WithLocalDetails(season.Overview, series.Genres).Stamp() != previousStamp)
            || !indexed.Matches(nfo)) return false;
        binding.Remove();
        nfo.Elements().Where(e => e.Name.LocalName is "originaltitle" or "plot" or "year" or "rating" or "genre").Remove();
        return true;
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
            ? metadata.Plot ?? season.Overview ?? (mismatch ? null : series.Overview) : series.Overview;
        var year = first ? metadata.Year ?? (mismatch ? null : series.ProductionYear) : series.ProductionYear ?? metadata.Year;
        var rating = first ? metadata.Rating ?? (mismatch ? null : series.CommunityRating) : series.CommunityRating ?? metadata.Rating;
        var genres = mismatch || metadata.UseGenres(series.Genres, first) ? metadata.Genres : series.Genres;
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
