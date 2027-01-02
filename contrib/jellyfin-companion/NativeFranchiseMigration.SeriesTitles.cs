using System.Xml;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Model.Entities;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    // The catalog supplies the display name. Only use release spellings to
    // recognize an old generated name, never to construct the replacement.
    private static NativeSeason? TitleSource(FranchiseGuide guide, NativeLayout layout, string root)
    {
        if (guide.ReplacesMovieTitle is { } movie)
        {
            if (movie != layout.Title || guide.Owner <= 0
                || guide.Releases.SingleOrDefault(r => r.AniListId == guide.Owner) is not
                    { Format: ReleaseFormat.Tv or ReleaseFormat.Ona, Alias: { } alias, SourceProviderId: int provider }
                || provider != guide.Owner) return null;
            return layout.Seasons.SingleOrDefault(s => !s.IsSpecials && s.AniListId == provider
                && s.SourceFolder == Path.Combine(root, alias));
        }

        if (!guide.CuratedReleaseOrder || guide.MetadataReleaseIds is not { Length: > 0 }
            || guide.MetadataSeason(layout.Seasons) is not { } source
            || guide.Releases.Single(r => r.AniListId == source.AniListId) is not
                { Format: ReleaseFormat.Tv or ReleaseFormat.Ona, Alias: { } folder } release
            || source.SourceFolder != Path.Combine(root, folder)) return null;

        // An escaped name or series prefix needs agreement from both the
        // release and its published folder. A bare substring is ambiguous.
        if (layout.Title == release.Title) return source;
        var spelling = release.Title.Replace('/', '+').Replace(": ", " - ", StringComparison.Ordinal);
        if (spelling == layout.Title && folder == spelling) return source;
        var separator = spelling.IndexOf(" - ", StringComparison.Ordinal);
        return separator > 0 && spelling[..separator] == layout.Title
            && folder.StartsWith(layout.Title + " - ", StringComparison.Ordinal) ? source : null;
    }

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
            var old = layout.Title;
            if (group.Guide is not { } guide
                || guide.Title == old || guide.Title.Length > 512 || guide.Title.Any(char.IsControl)
                || (group.CorrectedTitle is not null && group.CorrectedTitle != guide.Title)
                || guide.FranchiseId != layout.FranchiseId || !guide.FranchiseId.StartsWith("ryokan:", StringComparison.Ordinal)
                || guide.ParentFranchiseId is not null || !InScope(guide, scope)
                || pass.DeferredMaintenance.Contains(guide.FranchiseId) || pass.Findings.Keys.Any(key => key.Id == guide.FranchiseId)
                || !catalog.Franchises.Any(g => g.FranchiseId == guide.FranchiseId && SameGuide(g, guide))
                || !NativeViewBuilder.IsBelow(layout.SeriesPath, NativeLayoutState.LibraryPath)) continue;
            try
            {
                if (TitleSource(guide, layout, root) is not { } source
                    || new DirectoryInfo(layout.SeriesPath).LinkTarget is not null
                    || ScanRunning() || FindGroup(layout) is not { } series
                    || series.IsLocked || series.LockedFields.Contains(MetadataField.Name)
                    || (series.Name != old && series.Name != group.CorrectedTitle)) continue;
                if (guide.ReplacesMovieTitle is null && (series.GetProviderId("RyokanFranchise") != guide.FranchiseId
                    || !NativeViewBuilder.HasProvider(series, source.AniListId)
                    || FranchiseMetadata.Read(guide, source.AniListId, source.SourceFolder) is null)) continue;
                var path = Path.Combine(layout.SeriesPath, "tvshow.nfo");
                if (ReadTitleFile(path) is not { } text || GeneratedSeriesTitle(text, layout) is not { } currentTitle
                    || (currentTitle != old && currentTitle != guide.Title)) continue;
                var indexed = VerifyNative(layout, series);
                if (!indexed.Values.OfType<Season>().Any(s => s.ParentId == series.Id && s.IndexNumber == source.Number
                    && NativeViewBuilder.HasProvider(s, source.AniListId))) continue;
                if (PlayingSeries(layout))
                {
                    if (currentTitle == old || series.Name == old || indexed.Values.OfType<IHasSeries>().Any(i => i.SeriesName == old))
                        pass.DeferPlayback(guide, "Series labels");
                    continue;
                }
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
                        pass.Record(guide, SyncAction.Label);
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
                    if (PlayingSeries(layout))
                    {
                        pass.DeferPlayback(guide, "Series labels");
                        break;
                    }
                    item.SeriesName = guide.Title;
                    try
                    {
                        await child.UpdateToRepositoryAsync(ItemUpdateType.MetadataImport, token).ConfigureAwait(false);
                        pass.Record(guide, SyncAction.Label);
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
        var root = FranchiseMetadata.Parse(text);
        return root is not null && root.Elements("title").SingleOrDefault() is { HasElements: false } name
            && FranchiseMetadata.Owned(root, layout.FranchiseId)
            ? name.Value : null;
    }
}
