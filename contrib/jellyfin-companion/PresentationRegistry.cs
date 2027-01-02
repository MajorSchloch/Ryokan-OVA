using Jellyfin.Data.Enums;
using MediaBrowser.Controller.Dto;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Model.Querying;

namespace Jellyfin.Plugin.RyokanCompanion;

// Display only. The saved layout continues to own the filesystem paths,
// playback identities, maintenance cursors and rollback checkpoints.
internal static class PresentationRegistry
{
    // Display checks need the provider IDs in addition to the stored columns.
    // Avoid joining every image and user row for every episode. Never save a
    // partially loaded entity or reuse these options for a client response.
    internal static DtoOptions IdentityFields() => new(false)
    {
        Fields = [ItemFields.ProviderIds], EnableImages = false, EnableUserData = false
    };

    internal static IReadOnlyDictionary<string, NativeRegistration> Build(NativeRegistry registry)
    {
        var result = new Dictionary<string, NativeRegistration>(StringComparer.Ordinal);
        foreach (var entries in registry.Groups.GroupBy(g => g.Layout.SeriesPath, StringComparer.Ordinal))
        {
            if (entries.Count() != 1) continue;
            var group = entries.First();
            if (group.Guide is not { } guide || guide.FranchiseId == group.Layout.FranchiseId
                || MatchesOriginalOwner(group, guide, registry))
                result.Add(entries.Key, group);
        }
        return result;
    }

    // A season can be reidentified in Jellyfin without changing the saved
    // registration. Verify the current season set before applying a legacy
    // order, reusing the guide's visibility-filtered query when available.
    internal static bool IndexMatches(NativeRegistration group, Guid seriesId, ILibraryManager library,
        IEnumerable<Season>? indexed = null)
    {
        if (group.Guide is null || group.Layout.FranchiseId == group.Guide.FranchiseId) return true;
        indexed ??= library.GetItemList(new InternalItemsQuery
        {
            ParentId = seriesId, IncludeItemTypes = [BaseItemKind.Season], IsVirtualItem = false,
            DtoOptions = IdentityFields()
        }).OfType<Season>();
        var remaining = group.Layout.Seasons.ToDictionary(s => s.Number);
        foreach (var season in indexed)
        {
            if (season.ParentId != seriesId || season.IndexNumber is not int number
                || !remaining.Remove(number, out var saved)
                || season.Path != Path.GetDirectoryName(saved.Videos[0].TargetPath)
                || !NativeViewBuilder.HasProvider(season, saved.AniListId)) return false;
        }
        return remaining.Count == 0;
    }

    private static bool MatchesOriginalOwner(NativeRegistration group, FranchiseGuide guide, NativeRegistry registry)
    {
        var layout = group.Layout;
        if (guide.OwnerId is not > 0 || guide.FranchiseId?.StartsWith("ryokan:", StringComparison.Ordinal) != true
            || guide.ParentFranchiseId is not null || guide.PlaybackStorylines is { Length: > 0 }
            || layout.FranchiseId != FormattableString.Invariant($"anilist:{guide.OwnerId}")
            || !NativeViewBuilder.IsBelow(layout.SeriesPath, NativeLayoutState.LibraryPath)) return false;

        try
        {
            guide.Validate();
            // The same boundary check used for imports must identify exactly
            // this registration. The guide may also list releases with no files.
            if (!ReferenceEquals(NativeLibraryPlan.PreviousRegistration(guide, registry, layout.LibraryName), group))
                return false;
            var releases = guide.Releases.ToDictionary(r => r.AniListId);
            var owners = layout.Seasons.Where(s => !s.IsSpecials).ToDictionary(s => s.AniListId);
            if (!owners.TryGetValue(guide.Owner, out var owner)
                || Path.GetDirectoryName(owner.SourceFolder) is not { } root || !Path.IsPathFullyQualified(root))
                return false;
            var slots = new HashSet<int>();
            var specials = new HashSet<int>();
            var targets = new HashSet<string>(StringComparer.Ordinal);
            foreach (var season in layout.Seasons)
            {
                if (season.Number <= 0 || !slots.Add(season.Number) || season.Videos.Length == 0
                    || !owners.ContainsKey(season.AniListId) || (season.IsSpecials && !specials.Add(season.AniListId))
                    || releases[season.AniListId] is not { Alias: { } alias, SourceProviderId: int provider }
                    || provider != season.AniListId || season.SourceFolder != Path.Combine(root, alias)
                    || season.Videos.Any(v => !NativeViewBuilder.IsBelow(v.SourcePath, season.SourceFolder)
                        || !targets.Add(v.TargetPath) || Path.GetDirectoryName(v.TargetPath) !=
                            Path.Combine(layout.SeriesPath, FormattableString.Invariant($"Season {season.Number:00}")))) return false;
            }

            var aliases = new HashSet<string>(StringComparer.Ordinal);
            if (releases.Values.Any(r => (r.Alias is not null && !aliases.Add(r.Alias))
                || (r.SourceProviderId is int provider && provider != r.AniListId && owners.ContainsKey(provider)))) return false;
            foreach (var other in registry.Groups.Where(g => !ReferenceEquals(g, group)))
            {
                if (other.Layout.FranchiseId == layout.FranchiseId || other.Guide?.FranchiseId == guide.FranchiseId
                    || other.Layout.Seasons.Any(s => Path.GetDirectoryName(s.SourceFolder) == root
                        && aliases.Contains(Path.GetFileName(s.SourceFolder)))) return false;
            }
            return true;
        }
        catch (Exception error) when (error is InvalidDataException or InvalidOperationException or ArgumentException or KeyNotFoundException)
        {
            return false;
        }
    }
}
