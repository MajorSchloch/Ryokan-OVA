using System.Globalization;
using System.Text.Json;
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
        var groups = state.Presentation().Values;
        pass.MetadataScope = groups.Where(g => g.Guide is { } guide && InScope(guide, scope))
            .Select(g => g.Guide!.FranchiseId).ToHashSet(StringComparer.Ordinal);
        foreach (var group in groups)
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
                || group.Features?.Any(f => f.ReleaseId == owner.AniListId) == true) continue;

            try
            {
                if (new DirectoryInfo(layout.SeriesPath).LinkTarget is not null
                    || library.FindByPath(layout.SeriesPath, true) is not Series series || series.Path != layout.SeriesPath
                    || series.GetProviderId("RyokanFranchise") != layout.FranchiseId
                    || !PresentationRegistry.IndexMatches(group, series.Id, library)) continue;

                void Status(string[] kept, params string[] conflicts) =>
                    pass.Metadata[guide.FranchiseId] = new(guide.Title, kept, conflicts);
                if (series.IsLocked)
                {
                    Status(["Locked series"]);
                    continue;
                }
                var path = Path.Combine(layout.SeriesPath, "tvshow.nfo");
                if (ReadTitleFile(path) is not { } text || FranchiseMetadata.Parse(text) is not { } nfo
                    || !FranchiseMetadata.Owned(nfo, layout.FranchiseId)
                    || nfo.Elements("title").SingleOrDefault() is not { HasElements: false } title) continue;
                if (VerifiedSource(guide, owner, root, series, () => Status([], "Main release provider ID")) is not { } source)
                    continue;
                var (season, metadata) = source;
                var binding = nfo.Elements("uniqueid").SingleOrDefault(e => (string?)e.Attribute("type") != "RyokanFranchise");
                var current = series.GetProviderId(metadata.Provider);
                var indexed = FranchiseMetadata.Indexed(series, metadata.Provider, current ?? "");
                var kept = new List<string>();
                // Display titles belong to the separate, guarded title pass.
                if (title.Value != series.Name || series.Name != (group.CorrectedTitle ?? layout.Title)
                    || series.LockedFields.Contains(MetadataField.Name)) kept.Add("Name");

                if (binding is not null && ((string?)binding.Attribute("type") != metadata.Provider
                    || (current != binding.Value && !(current is null && binding.Value == metadata.Value)
                        && (string?)binding.Attribute("ryokanPrevious") != indexed.Stamp())))
                {
                    Status(kept.ToArray(), "Provider ID");
                    continue;
                }
                if (FranchiseMetadata.Stored(nfo, metadata.Provider, binding?.Value ?? "") is not { } file) continue;
                var locks = series.LockedFields.ToArray();
                var plan = PlanMetadata(guide, layout, root, series, binding, file, indexed, metadata, locks);
                if (plan is null)
                {
                    Status([.. kept, "Unverified previous source"]);
                    continue;
                }

                Status(kept.Concat(plan.Fields.Local).Concat(plan.Fields.Held.Except(plan.Conflicts))
                    .Distinct().ToArray(), plan.Conflicts);
                var next = plan.ForIndex(indexed);
                var indexChanged = next.Stamp() != indexed.Stamp();
                // Recheck the index before either write. Keep an exact before
                // and after receipt until Jellyfin confirms the intended merge.
                Series? Unchanged()
                {
                    if (PlayingSeries(layout))
                    {
                        if (indexChanged) pass.DeferPlayback(guide, "Series metadata");
                        return null;
                    }
                    if (ScanRunning()
                        || library.FindByPath(layout.SeriesPath, true) is not Series fresh
                        || fresh.Id != series.Id || fresh.IsLocked || !locks.SequenceEqual(fresh.LockedFields)
                        || fresh.GetProviderId("RyokanFranchise") != layout.FranchiseId
                        || FranchiseMetadata.Indexed(fresh, metadata.Provider, fresh.GetProviderId(metadata.Provider) ?? "")
                            .Stamp() != indexed.Stamp()) return null;
                    return fresh;
                }
                var receipt = JsonSerializer.Serialize(plan.Fields);
                if (binding is null || file.Stamp() != plan.Sidecar.Stamp() || indexChanged
                    || binding.Attribute("ryokanPrevious") is not null || (string?)binding.Attribute("ryokanFields") != receipt)
                {
                    var before = nfo.ToString();
                    if (binding is null)
                    {
                        binding = new XElement("uniqueid", new XAttribute("type", metadata.Provider));
                        nfo.Add(binding);
                    }
                    binding.Value = metadata.Value;
                    plan.Sidecar.UpdateFields(nfo, file);
                    binding.SetAttributeValue("ryokanSource", plan.Sidecar.Stamp());
                    binding.SetAttributeValue("ryokanFields", receipt);
                    binding.SetAttributeValue("ryokanPrevious", indexChanged ? indexed.Stamp() : null);
                    binding.SetAttributeValue("ryokanNext", indexChanged ? next.Stamp() : null);
                    binding.SetAttributeValue("ryokanBefore", indexChanged
                        ? JsonSerializer.Serialize(FranchiseFields.From(indexed)) : null);
                    var changed = nfo.ToString();
                    if (changed != before && (Unchanged() is null || !ReplaceGeneratedFile(path, text, changed))) continue;
                    if (changed != before) text = changed;
                }
                if (!indexChanged && series.HasImage(ImageType.Primary) && series.HasImage(ImageType.Backdrop)) continue;
                if (Unchanged() is not { } target || ReadTitleFile(path) != text) continue;
                var art = await ApplyOwner(target, season, owner, next, indexChanged,
                    BackdropSources(guide, layout, root, target, owner), token).ConfigureAwait(false);
                if (indexChanged) pass.Record(guide, SyncAction.Metadata);
                if (art) pass.Record(guide, SyncAction.Artwork);
            }
            catch (Exception error) when (error is IOException or UnauthorizedAccessException or XmlException
                or JsonException or InvalidDataException or InvalidOperationException or ArgumentException)
            {
                log.LogWarning(error, "Could not apply main release metadata for {Id}. Will retry.", guide.FranchiseId);
            }
        }
    }

    private (Season Season, FranchiseMetadata Data)? VerifiedSource(FranchiseGuide guide, NativeSeason slot,
        string root, Series series, Action? identityConflict = null)
    {
        if (slot.Videos.Length == 0 || guide.Releases.SingleOrDefault(r => r.AniListId == slot.AniListId) is not { Alias: { } alias }
            || slot.SourceFolder != Path.Combine(root, alias)
            || Path.GetDirectoryName(slot.Videos[0].TargetPath) is not { } path
            || library.FindByPath(path, true) is not Season season || season.Path != path
            || season.ParentId != series.Id || season.IndexNumber != slot.Number
            || !NativeViewBuilder.HasProvider(season, slot.AniListId)
            || FranchiseMetadata.Read(guide, slot.AniListId, slot.SourceFolder, identityConflict) is not { } data) return null;
        return (season, data.WithSynopsis(season.Overview));
    }

    private FranchiseReconciliation? PlanMetadata(FranchiseGuide guide, NativeLayout layout, string root, Series series,
        XElement? binding, FranchiseMetadata file, FranchiseMetadata live, FranchiseMetadata source, MetadataField[] locks)
    {
        FranchiseMetadata? PriorSource(string value)
        {
            if (!int.TryParse(value, NumberStyles.None, CultureInfo.InvariantCulture, out var number) || number == 0)
                return null;
            var id = source.Provider == "MyAnimeList" ? -number : number;
            return layout.Seasons.Where(s => s.AniListId == id && !s.IsSpecials).ToArray() is [var prior]
                ? VerifiedSource(guide, prior, root, series)?.Data : null;
        }

        if (binding is null)
        {
            // The original, unbound view sometimes acquired a provider's
            // automatic match. Only the verified catalog owner can repair it.
            var wrongMatch = live.Value.Length > 0 && live.Value != source.Value;
            if (wrongMatch && (source.Value != Math.Abs((long)guide.Owner).ToString(CultureInfo.InvariantCulture)
                || locks.Length != 0 || series.Name != (state.Find(layout.SeriesPath)?.CorrectedTitle ?? layout.Title))) return null;
            return FranchiseReconciliation.Initial(file, live, source, wrongMatch ? PriorSource(live.Value) : null, locks);
        }

        var stamp = (string?)binding.Attribute("ryokanSource");
        var fields = binding.Attribute("ryokanFields") is { } data ? FranchiseFields.Read(data) : null;
        if (binding.Attribute("ryokanPrevious") is { } priorIndex && file.Value == source.Value
            && (string?)binding.Attribute("ryokanNext") != live.Stamp())
        {
            if (binding.Attribute("ryokanNext") is null)
            {
                // Older versions only checkpointed an unedited full source.
                if (priorIndex.Value == live.Stamp() && file.Stamp() == stamp && source.Stamp() == stamp && locks.Length == 0)
                    return new(file, FranchiseFields.From(file), []);
            }
            else
            {
                if (fields is null || stamp != file.Stamp() || binding.Attribute("ryokanBefore") is not { } before) return null;
                live = FranchiseReconciliation.Resume(FranchiseFields.Read(before), fields, file, live);
            }
        }
        if (live.Value.Length != 0 && file.Value != live.Value) return null;
        var previous = source;
        if (file.Value != source.Value)
        {
            if (guide.MetadataReleaseIds is null || live.Value != file.Value
                || PriorSource(file.Value) is not { } verified
                || (stamp is null && file.Value != Math.Abs((long)guide.Owner).ToString(CultureInfo.InvariantCulture))) return null;
            previous = verified;
        }

        if (fields is null)
        {
            if (stamp is null && file.Value == source.Value)
                return FranchiseReconciliation.Initial(file, live, source, null, locks);
            // Reconstruct the old automatic values only from verified evidence.
            // Legacy groups had no stamp and were created from the owner.
            var generated = stamp switch
            {
                null => previous,
                _ when file.Stamp() == stamp => file,
                _ when live.Stamp() == stamp => live,
                _ when previous.Stamp() == stamp => previous,
                _ => null
            };
            if (generated is null) return null;
            fields = FranchiseFields.From(generated) with
            {
                Extra = generated.Genres.Except(previous.Genres, StringComparer.OrdinalIgnoreCase).ToArray()
            };
        }
        return FranchiseReconciliation.Plan(fields, file, live, source, locks);
    }

    // A backdrop can be missing even when the main release has a poster.
    // Only consult the publisher's ordered metadata candidates on the main
    // route. A different season never supplies the title, IDs or poster.
    private IEnumerable<string> BackdropSources(FranchiseGuide guide, NativeLayout layout, string root,
        Series series, NativeSeason owner)
    {
        foreach (var id in guide.MetadataReleaseIds ?? [])
        {
            if (id == owner.AniListId || !guide.Route.Any(r => r.AniListId == id && !r.Optional
                && r.Relation is ReleaseRelation.Main or ReleaseRelation.Sequel or ReleaseRelation.Prequel)) continue;
            if (layout.Seasons.Where(s => s.AniListId == id && !s.IsSpecials).ToArray() is not [var candidate]
                || guide.MetadataSeason([candidate]) is null
                || VerifiedSource(guide, candidate, root, series) is not { Season.IsLocked: false }) continue;
            yield return candidate.SourceFolder;
        }
    }

    private static async Task<bool> ApplyOwner(Series series, Season season, NativeSeason owner, FranchiseMetadata metadata,
        bool indexChanged, IEnumerable<string> backdropSources, CancellationToken token)
    {
        var images = FranchiseArtwork.Supply(series.Path, owner.SourceFolder, season, series, backdropSources);
        if (!indexChanged && images.Count == 0) return false;
        var previous = (series.OriginalTitle, series.Overview, series.Genres, series.ProductionYear, series.CommunityRating,
            series.ImageInfos, series.ProviderIds);
        var update = ItemUpdateType.MetadataImport;
        try
        {
            if (indexChanged)
            {
                series.ProviderIds = new Dictionary<string, string>(series.ProviderIds, StringComparer.OrdinalIgnoreCase)
                    { [metadata.Provider] = metadata.Value };
                (series.OriginalTitle, series.Overview, series.Genres, series.ProductionYear, series.CommunityRating) =
                    (metadata.OriginalTitle, metadata.Plot, metadata.Genres, metadata.Year, metadata.Rating);
            }
            if (images.Count > 0)
            {
                series.ImageInfos = [.. series.ImageInfos, .. images];
                update |= ItemUpdateType.ImageUpdate;
            }
            await series.UpdateToRepositoryAsync(update, token).ConfigureAwait(false);
            return images.Count > 0;
        }
        catch
        {
            (series.OriginalTitle, series.Overview, series.Genres, series.ProductionYear, series.CommunityRating,
                series.ImageInfos, series.ProviderIds) = previous;
            throw;
        }
    }
}
