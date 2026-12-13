using Jellyfin.Data.Enums;
using Jellyfin.Database.Implementations.Entities;
using MediaBrowser.Controller.Dto;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed record ReleaseView(string Title, string Format, string? Relation, string? Note, Guid? ItemId, bool Watched, int? ReleaseId, bool Optional = false);
public sealed record BranchView(string Title, IReadOnlyList<ReleaseView> Releases);
public sealed record GuideView(string? RouteLabel, string? RouteNote, IReadOnlyList<ReleaseView> Route,
    IReadOnlyList<BranchView> OptionalBranches, IReadOnlyList<BranchView> Storylines, WatchPlan Playback, string? NativeTvNote);

public sealed class FranchiseLibrary(ILibraryManager library, IDtoService dto, NativeLayoutState state)
{
    internal static FranchiseGuide? ReadGuide() =>
        FranchiseGuide.Read(Path.Combine(Plugin.Instance.DataFolderPath, "franchise.json"));

    public GuideView? GetGuide(Guid itemId, User user)
    {
        if (library.GetItemById(itemId) is not Series series
            || !NativeViewBuilder.IsBelow(series.Path, NativeLayoutState.LibraryPath) || !series.IsVisible(user))
        {
            return null;
        }

        var entry = state.Find(series.Path);
        var layout = entry?.Layout;
        var guide = entry?.Guide ?? ReadGuide();
        if (guide is null || layout is null || (entry?.Guide is null && layout.FranchiseId != guide.FranchiseId))
        {
            return null;
        }

        var folder = library.GetVirtualFolders().SingleOrDefault(folder => folder.Name == layout.LibraryName);
        if (folder is null || !Guid.TryParse(folder.ItemId, out var libraryId)
            || library.GetItemById(libraryId) is not Folder anime || !anime.IsVisible(user))
        {
            return null;
        }

        var visible = library.GetItemList(new InternalItemsQuery(user)
        {
            ParentId = series.Id, Recursive = true,
            IncludeItemTypes = [BaseItemKind.Season, BaseItemKind.Episode],
            IsVirtualItem = false
        });
        var byNumber = visible.OfType<Season>().Where(season => season.IndexNumber.HasValue)
            .ToDictionary(season => season.IndexNumber!.Value);
        var assignments = layout.Seasons.Where(season => !season.IsSpecials)
            .ToDictionary(season => season.AniListId, season => season.Number);
        var releases = guide.Releases.ToDictionary(release => release.AniListId);
        var titles = releases.ToDictionary(entry => entry.Key, entry => entry.Value.Title);
        var userData = dto.GetBaseItemDtos(visible, new DtoOptions(false)
        {
            EnableImages = false,
            EnableUserData = true
        }, user).ToDictionary(item => item.Id, item => item.UserData);
        var episodes = visible.OfType<Episode>().Where(item => !string.IsNullOrEmpty(item.Path))
            .ToDictionary(item => item.Path, StringComparer.Ordinal);
        var files = new Dictionary<int, IReadOnlyList<WatchFile>>();
        var features = entry?.Features ?? [];
        var featureItems = new Dictionary<int, (Guid Id, bool Played)>();
        if (features.Length > 0)
        {
            var extras = series.GetExtras(user).ToDictionary(item => item.Path, StringComparer.Ordinal);
            foreach (var feature in features)
            {
                if (!extras.TryGetValue(feature.ExtraPath, out var extra)) continue;
                var info = dto.GetBaseItemDtos([extra], new DtoOptions(false) { EnableImages = false, EnableUserData = true }, user).Single();
                featureItems.Add(feature.ReleaseId, (info.Id, info.UserData?.Played == true));
            }
        }
        var specials = new List<(int Parent, WatchFile File)>();
        foreach (var season in layout.Seasons)
        {
            if (!byNumber.TryGetValue(season.Number, out var parent)) continue;
            var found = new List<WatchFile>();
            foreach (var video in season.Videos.OrderBy(video => video.Number))
            {
                if (!episodes.TryGetValue(video.TargetPath, out var item) || item.ParentId != parent.Id
                    || item.IndexNumber != video.Number || (item.IndexNumberEnd ?? video.Number) != (video.End ?? video.Number))
                    continue;
                var data = userData.GetValueOrDefault(item.Id);
                found.Add(new WatchFile(video.Number, video.End ?? video.Number, item.Id, item.Name,
                    data?.Played == true, data?.PlaybackPositionTicks ?? 0, data?.LastPlayedDate, video.SpecialAniListId));
            }
            if (season.IsSpecials) specials.AddRange(found.Select(file => (season.AniListId, file)));
            else files.Add(season.AniListId, found);
        }

        // A Season 0 number is local to its parent. Only use a separate media ID
        // or a declared parent, slot and indexed title. Both sides must be unique.
        var attached = new Dictionary<int, WatchFile>();
        var identified = new HashSet<Guid>();
        var matches = (from release in releases.Values
                       from special in specials
                       where MatchesSpecial(release, special.Parent, special.File)
                       select (release.AniListId, special.File)).ToArray();
        var byRelease = matches.ToLookup(match => match.AniListId);
        foreach (var group in matches.GroupBy(match => match.File.Id))
        {
            if (group.Count() != 1) continue;
            var match = group.Single();
            if (byRelease[match.AniListId].Count() != 1) continue;
            identified.Add(match.File.Id);
            if (assignments.ContainsKey(match.AniListId)) continue;
            attached.Add(match.AniListId, match.File);
            files[match.AniListId] = [match.File with { Number = 1, End = 1 }];
        }

        ReleaseView View(GuideRelease release)
        {
            if (featureItems.TryGetValue(release.AniListId, out var feature))
                return new ReleaseView(release.Title, FormatLabel(release.Format), RelationLabel(release, titles),
                    release.Note, feature.Id, feature.Played, release.AniListId, release.Optional);
            var item = assignments.TryGetValue(release.AniListId, out var number) ? byNumber.GetValueOrDefault(number) : null;
            var special = attached.GetValueOrDefault(release.AniListId);
            return new ReleaseView(release.Title, FormatLabel(release.Format), RelationLabel(release, titles),
                release.Note, item?.Id ?? special?.Id,
                item is null ? special?.Played == true : userData.GetValueOrDefault(item.Id)?.Played == true, release.AniListId, release.Optional);
        }

        BranchView Section(GuideBranch branch) => new(branch.Title, branch.Releases.Select(View).ToArray());

        var branches = guide.OptionalBranches.Select(Section).ToList();
        var unplaced = specials.Where(s => !identified.Contains(s.File.Id)).Select(s =>
            new ReleaseView(s.File.Name, "Special", titles[s.Parent], "Watch position unknown.",
                s.File.Id, s.File.Played, null)).ToArray();
        if (unplaced.Length > 0) branches.Add(new BranchView("Additional specials", unplaced));
        IReadOnlyList<GuideRelease> route = guide.Route.Count > 0 ? guide.Route : [releases[guide.Owner]];
        string? nativeTvNote = null;
        if (entry is not null && NativeWatchOrder.Enrolled(guide.FranchiseId))
        {
            try
            {
                if (!NativeWatchOrder.Desired(guide, entry).SequenceEqual(features) || guide.Route.Any(release =>
                    (files.GetValueOrDefault(release.AniListId) ?? []).Sum(file => file.End - file.Number + 1) != release.Episodes))
                    nativeTvNote = "Jellyfin's native order has a pending update. Use Watch next for the Ryokan route.";
            }
            catch (InvalidOperationException error)
            {
                nativeTvNote = error.Message + " Use Watch next for the Ryokan route.";
            }
        }
        return new GuideView(guide.Route.Count > 0 ? guide.RouteLabel : "Release order", guide.RouteNote,
            route.Select(View).ToArray(), branches, (guide.Storylines ?? []).Select(Section).ToArray(),
            WatchRoute.For(route, release => files.GetValueOrDefault(release.AniListId) ?? []), nativeTvNote);
    }

    internal static bool MatchesSpecial(GuideRelease release, int parent, WatchFile file)
    {
        if (file.Number != file.End || release.AniListId == parent) return false;
        if (file.SpecialAniListId is int id)
            return release.AniListId == id && (release.Episodes == 1 || release.Format == ReleaseFormat.Movie);
        return release.SpecialSource is { } source && source.ParentId == parent && source.Episode == file.Number
            && string.Equals(source.Title.Trim(), file.Name.Trim(), StringComparison.OrdinalIgnoreCase);
    }

    private static string FormatLabel(ReleaseFormat format) => format switch
    {
        ReleaseFormat.Tv => "TV series",
        ReleaseFormat.Ona => "Online series",
        ReleaseFormat.Ova => "OVA",
        ReleaseFormat.Movie => "Movie",
        ReleaseFormat.Special => "Special",
        _ => "Other"
    };

    private static string? RelationLabel(GuideRelease release, IReadOnlyDictionary<int, string> titles)
    {
        var title = release.RelatedTo is int id ? titles[id] : null;
        return release.Relation switch
        {
            ReleaseRelation.Prequel => title is null ? "Prequel" : $"Prequel to {title}",
            ReleaseRelation.Sequel => title is null ? "Sequel" : $"Sequel to {title}",
            ReleaseRelation.SideStory => title is null ? "Side story" : $"Side story of {title}",
            ReleaseRelation.SpinOff => title is null ? "Spin-off" : $"Spin-off of {title}",
            ReleaseRelation.Recap => title is null ? "Recap" : $"Recap of {title}",
            ReleaseRelation.Compilation => "Compilation",
            ReleaseRelation.Alternate => title is null ? "Alternate version" : $"Alternate version of {title}",
            ReleaseRelation.SharedUniverse => title is null ? "Shared universe" : $"Shares a universe with {title}",
            _ => null
        };
    }
}
