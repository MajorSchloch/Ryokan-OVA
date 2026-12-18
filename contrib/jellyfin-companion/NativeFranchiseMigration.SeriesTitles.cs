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
    // Layout.Title is part of the durable source inventory. Record the second
    // acceptable name separately before touching the NFO, so a scan or restart
    // between writes cannot invalidate the active replacement cursor.
    private async Task RefreshSeriesTitles(FranchiseCatalog catalog, string root, HashSet<string> scope,
        SyncPass pass, CancellationToken token)
    {
        foreach (var group in state.Registry().Groups)
        {
            token.ThrowIfCancellationRequested();
            var layout = group.Layout;
            if (group.Guide is not { ReplacesMovieTitle: { } old } guide || old != layout.Title
                || guide.Title == old || guide.Title.Length > 512 || guide.Title.Any(char.IsControl)
                || (group.CorrectedTitle is not null && group.CorrectedTitle != guide.Title)
                || guide.FranchiseId != layout.FranchiseId || !guide.FranchiseId.StartsWith("ryokan:", StringComparison.Ordinal)
                || guide.ParentFranchiseId is not null || !InScope(guide, scope)
                || pass.DeferredMaintenance.Contains(guide.FranchiseId) || pass.Findings.Keys.Any(key => key.Id == guide.FranchiseId)
                || !catalog.Franchises.Any(g => g.FranchiseId == guide.FranchiseId && SameGuide(g, guide))
                || guide.Releases.SingleOrDefault(r => r.AniListId == guide.Owner) is not
                    { Format: ReleaseFormat.Tv or ReleaseFormat.Ona, Alias: { } alias, SourceProviderId: int provider }
                || provider <= 0 || provider != guide.Owner
                || !layout.Seasons.Any(s => !s.IsSpecials && s.AniListId == guide.Owner && s.SourceFolder == Path.Combine(root, alias))
                || !NativeViewBuilder.IsBelow(layout.SeriesPath, NativeLayoutState.LibraryPath)) continue;
            try
            {
                if (new DirectoryInfo(layout.SeriesPath).LinkTarget is not null
                    || PlayingSeries(layout) || ScanRunning() || FindGroup(layout) is not { } series
                    || series.IsLocked || series.LockedFields.Contains(MetadataField.Name)
                    || (series.Name != old && series.Name != group.CorrectedTitle)) continue;
                var path = Path.Combine(layout.SeriesPath, "tvshow.nfo");
                if (ReadTitleFile(path) is not { } text || GeneratedSeriesTitle(text, layout) is not { } currentTitle
                    || (currentTitle != old && currentTitle != guide.Title)) continue;
                var indexed = VerifyNative(layout);
                if (!indexed.Values.OfType<Season>().Any(s => NativeViewBuilder.HasProvider(s, provider)
                    && layout.Seasons.Any(slot => slot.AniListId == guide.Owner && slot.Number == s.IndexNumber))) continue;
                if (group.CorrectedTitle is null)
                {
                    var current = state.Registry();
                    state.SaveRegistry(new NativeRegistry(Guid.NewGuid(), current.Groups.Select(g =>
                        g == group ? g with { CorrectedTitle = guide.Title } : g).ToArray()));
                }
                if (currentTitle == old && !ReplaceGeneratedTitle(path, text, old, guide.Title)) continue;
                if (series.Name == old)
                {
                    series.Name = guide.Title;
                    try
                    {
                        await series.UpdateToRepositoryAsync(ItemUpdateType.MetadataImport, token).ConfigureAwait(false);
                    }
                    catch
                    {
                        series.Name = old;
                        throw;
                    }
                }
                // Jellyfin also caches the parent title on its native seasons and episodes.
                foreach (var child in indexed.Values)
                {
                    if (child.IsLocked || child.LockedFields.Contains(MetadataField.Name)
                        || child is not IHasSeries item || item.SeriesId != series.Id || item.SeriesName != old) continue;
                    item.SeriesName = guide.Title;
                    try
                    {
                        await child.UpdateToRepositoryAsync(ItemUpdateType.MetadataImport, token).ConfigureAwait(false);
                    }
                    catch
                    {
                        item.SeriesName = old;
                        throw;
                    }
                }
            }
            catch (Exception error) when (error is IOException or UnauthorizedAccessException or XmlException
                or InvalidDataException or InvalidOperationException or ArgumentException)
            {
                log.LogWarning(error, "Could not apply a verified franchise title for {Id}. Will retry.", guide.FranchiseId);
            }
        }
    }

    private static string? GeneratedSeriesTitle(string text, NativeLayout layout)
    {
        using var reader = XmlReader.Create(new StringReader(text), new XmlReaderSettings
        {
            DtdProcessing = DtdProcessing.Prohibit,
            MaxCharactersInDocument = 65536
        });
        var root = XDocument.Load(reader).Root;
        return root?.Name == "tvshow" && root.Elements("title").SingleOrDefault() is { HasElements: false } name
            && root.Elements("uniqueid").SingleOrDefault() is { } id
            && id.Attribute("type")?.Value == "RyokanFranchise" && id.Value == layout.FranchiseId
            && !root.Elements().Any(e => e.Name.LocalName.ToLowerInvariant() is "lockdata" or "lockedfields")
            ? name.Value : null;
    }
}
