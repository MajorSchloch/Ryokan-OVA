using Jellyfin.Data.Enums;
using Jellyfin.Database.Implementations.Entities;
using MediaBrowser.Controller.Dto;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed record ReleaseView(string Title, string Format, string? Relation, string? Note, Guid? ItemId, bool Watched);
public sealed record BranchView(string Title, IReadOnlyList<ReleaseView> Releases);
public sealed record GuideView(string? RouteLabel, string? RouteNote, IReadOnlyList<ReleaseView> Route,
    IReadOnlyList<BranchView> OptionalBranches, IReadOnlyList<BranchView> Storylines);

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
            ParentId = series.Id,
            IncludeItemTypes = [BaseItemKind.Season],
            IsVirtualItem = false
        });
        var byNumber = visible.OfType<Season>().Where(season => season.IndexNumber.HasValue)
            .ToDictionary(season => season.IndexNumber!.Value);
        var assignments = layout.Seasons.Where(season => !season.IsSpecials)
            .ToDictionary(season => season.AniListId, season => season.Number);
        var titles = guide.Releases.ToDictionary(release => release.AniListId, release => release.Title);
        var watched = dto.GetBaseItemDtos(visible, new DtoOptions(false)
        {
            EnableImages = false,
            EnableUserData = true
        }, user).Where(item => item.UserData?.Played == true).Select(item => item.Id).ToHashSet();

        ReleaseView View(GuideRelease release)
        {
            var item = assignments.TryGetValue(release.AniListId, out var number) ? byNumber.GetValueOrDefault(number) : null;
            return new ReleaseView(release.Title, FormatLabel(release.Format), RelationLabel(release, titles),
                release.Note, item?.Id, item is not null && watched.Contains(item.Id));
        }

        BranchView Section(GuideBranch branch) => new(branch.Title, branch.Releases.Select(View).ToArray());

        return new GuideView(guide.RouteLabel, guide.RouteNote, guide.Route.Select(View).ToArray(),
            guide.OptionalBranches.Select(Section).ToArray(), (guide.Storylines ?? []).Select(Section).ToArray());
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
