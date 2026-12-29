using Jellyfin.Data.Enums;
using Jellyfin.Database.Implementations.Entities;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;

namespace Jellyfin.Plugin.RyokanCompanion;

internal sealed record EpisodeCounter(int First, int Last, int? Total, int Remaining, string? NextGap,
    int Available, int Upcoming, string? CompactSeriesName);

public sealed partial class FranchiseLibrary
{
    // Count from the playing file, even on a rewatch. Do not query user history,
    // follow a queue into another release or treat the last download as a finale.
    internal EpisodeCounter? GetCounter(Guid itemId, User user)
    {
        if (library.GetItemById<Episode>(itemId, user) is not { IndexNumber: > 0, ParentIndexNumber: > 0 } item
            || library.GetItemById<Season>(item.ParentId, user) is not { } season
            || library.GetItemById<Series>(item.SeriesId, user) is not { } series
            || season.ParentId != series.Id || season.IndexNumber != item.ParentIndexNumber
            || !NativeViewBuilder.IsBelow(item.Path, season.Path) || !NativeViewBuilder.IsBelow(season.Path, series.Path))
            return null;

        var group = state.Presentation().GetValueOrDefault(series.Path);
        var name = group?.Layout.LibraryName ?? Plugin.Instance.Configuration.LibraryName;
        var folder = library.GetVirtualFolders().SingleOrDefault(folder => folder.Name == name);
        if (folder is null || !Guid.TryParse(folder.ItemId, out var libraryId)
            || library.GetItemById(libraryId) is not Folder anime || !anime.IsVisible(user)) return null;

        int releaseId;
        int? total;
        EpisodeAvailability availability;
        EpisodeAvailabilityCache.SeasonHint? hint = null;
        string? compact = null;
        NativeSeason? saved = null;
        if (group is not null)
        {
            var guide = group.Guide ?? ReadGuide();
            if (guide is null || (group.Guide is null && group.Layout.FranchiseId != guide.FranchiseId)
                || !NativeViewBuilder.IsBelow(series.Path, NativeLayoutState.LibraryPath)
                || !PresentationRegistry.IndexMatches(group, series.Id, library)) return null;
            saved = group.Layout.Seasons.SingleOrDefault(s => s.Number == season.IndexNumber);
            if (saved is null || saved.IsSpecials
                || guide.Releases.SingleOrDefault(r => r.AniListId == saved.AniListId) is not { } release
                || release.Format is not (ReleaseFormat.Tv or ReleaseFormat.Ona or ReleaseFormat.Ova)
                || release.SpecialSource is not null || release.Optional
                || !NativeViewBuilder.HasProvider(season, release.SourceProviderId ?? release.AniListId)) return null;
            releaseId = release.AniListId;
            total = release.Episodes;
            availability = state.Availability.Read(group);
            if (Path.GetDirectoryName(saved.SourceFolder) is { } parent && release.Alias is { } alias
                && Path.GetFileName(saved.SourceFolder) == alias
                && state.Availability.CounterHint(parent, alias) is { } currentHint
                && currentHint.SourceProviderId == release.SourceProviderId
                && (total is null || currentHint.Total == total))
            {
                hint = currentHint;
                total ??= hint.Total;
                // A movie or a bonus does not turn a single series into two
                // seasons. A later season alone can still occupy native slot 1.
                if (hint.SingleMainSeason && season.IndexNumber == 1
                    && release.Format is ReleaseFormat.Tv or ReleaseFormat.Ona
                    && release.Relation is ReleaseRelation.Main or ReleaseRelation.Prequel
                    && ReleaseNames.ExplicitSeason(guide.Title, release)?.Number is not > 1
                    && !guide.Releases.Any(r => r.AniListId != releaseId && r.SourceProviderId.HasValue
                        && !r.Optional && r.Format is ReleaseFormat.Tv or ReleaseFormat.Ona
                        && r.Relation is ReleaseRelation.Main or ReleaseRelation.Prequel or ReleaseRelation.Sequel))
                    compact = series.Name;
            }
        }
        else
        {
            // The folder and provider must both identify one Ryokan release.
            // Never apply anime counts to unrelated libraries or a grouped original.
            if (season.IndexNumber != 1 || Path.GetDirectoryName(series.Path) is not { } root
                || !folder.Locations.Contains(root, StringComparer.Ordinal)
                || state.Registry().Groups.Any(g => g.Layout.Seasons.Any(s => s.SourceFolder == series.Path))
                || state.Availability.CounterHint(root, Path.GetFileName(series.Path)) is not { } source
                || !NativeViewBuilder.HasProvider(series, source.SourceProviderId)) return null;
            hint = source;
            if (source.SingleMainSeason) compact = series.Name;
            releaseId = source.SourceProviderId;
            total = source.Total;
            // No registered file map to distinguish a gap from a hidden item.
            availability = EpisodeAvailability.Empty;
        }

        if (total is <= 1 or > EpisodeAvailability.MaxEpisode) return null;
        var files = library.GetItemList(new InternalItemsQuery(user)
        {
            ParentId = season.Id, IncludeItemTypes = [BaseItemKind.Episode], IsVirtualItem = false,
            GroupByPresentationUniqueKey = false
        }).OfType<Episode>().ToDictionary(e => e.Path, StringComparer.Ordinal);
        if (saved is not null) availability.Restrict(saved, true, files);
        var videos = saved?.Videos.ToDictionary(v => v.TargetPath, StringComparer.Ordinal);
        var spans = new Dictionary<int, (int End, Episode File)>();
        var previous = 0;
        foreach (var file in files.Values.OrderBy(e => e.IndexNumber))
        {
            if (file.SeriesId != series.Id || file.ParentId != season.Id || file.ParentIndexNumber != season.IndexNumber
                || file.IndexNumber is not int number || number <= previous
                || !NativeViewBuilder.IsBelow(file.Path, season.Path)) return null;
            var end = file.IndexNumberEnd ?? number;
            if (end < number || end > (total ?? EpisodeAvailability.MaxEpisode)) return null;
            if (videos is not null && (!videos.TryGetValue(file.Path, out var video) || video.Number != number
                || (video.End ?? number) != end || video.SpecialAniListId.HasValue)) return null;
            spans.Add(number, (end, file));
            previous = end;
        }

        bool Playable(Episode file) => videos is null
            ? new FileInfo(file.Path) is { Exists: true, Length: > 0 }
            : EpisodeAvailability.Playable(videos[file.Path]);

        var first = item.IndexNumber.Value;
        if (!spans.TryGetValue(first, out var current) || current.File.Id != itemId || !Playable(current.File))
            return null;
        var last = current.End;
        var available = 0;
        var upcoming = 0;
        var scheduled = hint?.Upcoming?.ToHashSet();
        var through = total ?? Math.Max(Math.Max(previous, scheduled?.DefaultIfEmpty().Max() ?? 0),
            availability.Monitored(releaseId).DefaultIfEmpty().Max());
        string? gap = null;
        // Files past a gap still count as available, but never clear the
        // warning at the next required episode or change the playback queue.
        var next = true;
        var contiguous = true;
        for (var n = last + 1; n <= through; n++)
        {
            if (spans.TryGetValue(n, out var following) && Playable(following.File))
            {
                if (total.HasValue || contiguous) available += following.End - n + 1;
                next = false;
                n = following.End;
                continue;
            }
            var status = availability.Status(releaseId, n);
            var future = status == "upcoming" || scheduled?.Contains(n) == true;
            if (future) upcoming++;
            if (status == "unmonitored") continue;
            contiguous = false;
            if (!next) continue;
            next = false;
            gap = status switch
            {
                "pending" or "validating" => "pending",
                _ when future => "upcoming",
                "required" or "held" => "unavailable",
                _ => null
            };
        }
        if (!total.HasValue && available == 0 && upcoming == 0 && gap is null && compact is null) return null;
        return new EpisodeCounter(first, last, total, total - last ?? available, gap, available, upcoming, compact);
    }
}
