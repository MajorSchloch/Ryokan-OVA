using System.Globalization;
using Jellyfin.Data.Enums;

using Jellyfin.Database.Implementations.Entities;
using Jellyfin.Database.Implementations.Enums;
using MediaBrowser.Controller.Collections;
using MediaBrowser.Controller.Dto;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.Movies;
using MediaBrowser.Controller.Library;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed record ReleaseView(string Title, string Format, string? Relation, string? Note, Guid? ItemId, bool Watched);
public sealed record BranchView(string Title, IReadOnlyList<ReleaseView> Releases);
public sealed record GuideView(string? RouteNote, IReadOnlyList<ReleaseView> Route, IReadOnlyList<BranchView> OptionalBranches);

public sealed class FranchiseLibrary(
    ILibraryManager library, ICollectionManager collections, IDtoService dto, ILogger<FranchiseLibrary> log)
{
    private const string OwnerKey = "RyokanFranchise";
    private const string AniListKey = "AniList";
    private readonly SemaphoreSlim syncLock = new(1);

    private static FranchiseGuide? ReadGuide() =>
        FranchiseGuide.Read(Path.Combine(Plugin.Instance.DataFolderPath, "franchise.json"));

    public async Task Sync(CancellationToken cancellationToken)
    {
        await syncLock.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            var guide = ReadGuide() ?? throw new InvalidDataException("Save franchise.json in the Ryokan Companion data folder first.");
            var libraryId = AnimeLibraryId();
            var wanted = guide.Releases.Select(release => release.AniListId).ToHashSet();
            var anime = library.GetItemList(new InternalItemsQuery
            {
                ParentId = libraryId,
                Recursive = true,
                IncludeItemTypes = [BaseItemKind.Series, BaseItemKind.Movie]
            });
            var members = MatchReleases(anime)
                .Where(pair => wanted.Contains(pair.Key))
                .Select(pair => pair.Value.Id)
                .ToHashSet();
            if (members.Count == 0)
            {
                throw new InvalidOperationException("No guide releases have an unambiguous AniList match in the configured library.");
            }

            var boxSets = library.GetItemList(new InternalItemsQuery { IncludeItemTypes = [BaseItemKind.BoxSet] });
            var owned = boxSets.OfType<BoxSet>().SingleOrDefault(item => IsOwned(item, guide.FranchiseId));
            if (boxSets.Any(item => item.Id != owned?.Id && string.Equals(item.Name, guide.Title, StringComparison.OrdinalIgnoreCase)))
            {
                throw new InvalidOperationException("A collection with this title already exists outside Ryokan Companion.");
            }

            cancellationToken.ThrowIfCancellationRequested();
            if (owned is null)
            {
                await collections.CreateCollectionAsync(new CollectionCreationOptions
                {
                    Name = guide.Title,
                    IsLocked = true,
                    ProviderIds = new Dictionary<string, string> { [OwnerKey] = guide.FranchiseId },
                    ItemIdList = members.Select(id => id.ToString("N")).ToArray()
                }).ConfigureAwait(false);
            }
            else
            {
                var current = owned.GetLinkedChildren().Select(item => item.Id).ToHashSet();
                var missing = members.Except(current).ToArray();
                var stale = current.Except(members).ToArray();
                if (missing.Length > 0)
                {
                    await collections.AddToCollectionAsync(owned.Id, missing).ConfigureAwait(false);
                }

                if (stale.Length > 0)
                {
                    await collections.RemoveFromCollectionAsync(owned.Id, stale).ConfigureAwait(false);
                }
            }

            log.LogInformation("Synced {FranchiseId} collection with {Count} existing items", guide.FranchiseId, members.Count);
        }
        finally
        {
            syncLock.Release();
        }
    }

    public GuideView? GetGuide(Guid collectionId, User user)
    {
        if (library.GetItemById(collectionId) is not BoxSet collection
            || !collection.ProviderIds.ContainsKey(OwnerKey) || !collection.IsVisible(user))
        {
            return null;
        }

        var guide = ReadGuide();
        if (guide is null || !IsOwned(collection, guide.FranchiseId))
        {
            return null;
        }

        var libraryId = AnimeLibraryId();
        if (library.GetItemById(libraryId) is not Folder anime || !anime.IsVisible(user))
        {
            return null;
        }

        var linked = collection.GetLinkedChildren().Select(item => item.Id).ToArray();
        var visible = linked.Length == 0 ? [] : library.GetItemList(new InternalItemsQuery(user)
        {
            ParentId = libraryId,
            Recursive = true,
            ItemIds = linked,
            IncludeItemTypes = [BaseItemKind.Series, BaseItemKind.Movie]
        });
        var items = MatchReleases(visible);
        var titles = guide.Releases.ToDictionary(release => release.AniListId, release => release.Title);
        var watched = dto.GetBaseItemDtos(items.Values.ToArray(), new DtoOptions(false)
        {
            EnableImages = false,
            EnableUserData = true
        }, user).Where(item => item.UserData?.Played == true).Select(item => item.Id).ToHashSet();
        ReleaseView View(GuideRelease release)
        {
            items.TryGetValue(release.AniListId, out var item);
            return new ReleaseView(
                release.Title, FormatLabel(release.Format), RelationLabel(release, titles), release.Note, item?.Id,
                item is not null && watched.Contains(item.Id));
        }

        return new GuideView(guide.RouteNote, guide.Route.Select(View).ToArray(),
            guide.OptionalBranches.Select(branch => new BranchView(branch.Title, branch.Releases.Select(View).ToArray())).ToArray());
    }

    private Guid AnimeLibraryId()
    {
        var name = Plugin.Instance.Configuration.LibraryName;
        var folder = library.GetVirtualFolders().SingleOrDefault(folder => string.Equals(folder.Name, name, StringComparison.Ordinal));
        if (folder is null || !Guid.TryParse(folder.ItemId, out var id))
        {
            throw new InvalidOperationException("The configured Jellyfin library does not exist.");
        }

        return id;
    }

    private static bool IsOwned(BaseItem item, string id) =>
        item.ProviderIds.TryGetValue(OwnerKey, out var owner) && owner == id;

    private static Dictionary<int, BaseItem> MatchReleases(IEnumerable<BaseItem> items) =>
        items.Select(item => (Item: item, Id: AniListId(item))).Where(match => match.Id > 0)
            .GroupBy(match => match.Id).Where(group => group.Count() == 1)
            .ToDictionary(group => group.Key, group => group.Single().Item);

    private static int AniListId(BaseItem item)
    {
        var values = item.ProviderIds.Where(pair => pair.Key.Equals(AniListKey, StringComparison.OrdinalIgnoreCase))
            .Select(pair => pair.Value).Distinct().ToArray();
        return values.Length == 1 && int.TryParse(values[0], NumberStyles.None, CultureInfo.InvariantCulture, out var id)
            ? id
            : 0;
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
