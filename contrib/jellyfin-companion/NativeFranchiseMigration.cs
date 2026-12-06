using System.Text.Json;
using Jellyfin.Data.Enums;
using Jellyfin.Database.Implementations.Entities;
using MediaBrowser.Controller.Collections;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.Movies;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Controller.Session;
using MediaBrowser.Model.Configuration;
using MediaBrowser.Model.Dto;
using MediaBrowser.Model.Entities;
using MediaBrowser.Model.Tasks;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

internal sealed record PlaybackRecord(Guid UserId, Guid OriginalId, Guid NativeId, UpdateUserItemDataDto Data);

public sealed class NativeFranchiseMigration(
    ILibraryManager library, IUserManager users, IUserDataManager userData, ISessionManager sessions,
    ICollectionManager collections, ITaskManager tasks, NativeLayoutState state, ILogger<NativeFranchiseMigration> log)
{
    private readonly SemaphoreSlim operation = new(1);

    public async Task Prepare(CancellationToken cancellationToken)
    {
        await operation.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            var guide = FranchiseLibrary.ReadGuide()
                ?? throw new InvalidOperationException("Save the franchise.json guide before preparing a native view.");
            var (name, id, _) = Library();
            var layout = NativeLayoutState.Read() ?? NativeViewBuilder.Build(guide, name, id, library);
            CheckLayout(layout, guide.FranchiseId, name);
            log.LogInformation("Prepared native franchise {FranchiseId}: {Count} videos in {Seasons} seasons",
                layout.FranchiseId, layout.Seasons.Sum(season => season.Videos.Length), layout.Seasons.Length);
        }
        finally
        {
            operation.Release();
        }
    }

    public async Task Activate(CancellationToken cancellationToken)
    {
        await operation.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            var guide = FranchiseLibrary.ReadGuide() ?? throw new InvalidOperationException("The franchise guide is unavailable.");
            var layout = NativeLayoutState.Read() ?? throw new InvalidOperationException("Prepare the native franchise view first.");
            var (name, _, locations) = Library();
            CheckLayout(layout, guide.FranchiseId, name);
            if (state.IsActive)
            {
                VerifyNative(layout);
                if (HasOriginalReleases(layout))
                {
                    await ScanLibrary(cancellationToken).ConfigureAwait(false);
                    VerifyCutover(layout);
                }

                await RemoveLegacyCollection(layout.FranchiseId).ConfigureAwait(false);
                return;
            }

            var originals = Originals(layout);
            RequireIdle(originals.Keys);
            PlaybackRecord[] records;
            try
            {
                if (!locations.Contains(NativeLayoutState.LibraryPath, StringComparer.Ordinal))
                {
                    library.AddMediaPath(name, new MediaPathInfo(NativeLayoutState.LibraryPath));
                }
                await ScanLibrary(cancellationToken).ConfigureAwait(false);

                var native = VerifyNative(layout);
                var identities = originals.ToDictionary(pair => pair.Key, pair => native[pair.Value]);
                RequireIdle(identities.Keys.Concat(identities.Values.Select(item => item.Id)));
                records = Snapshot(identities);
                SaveReceipt(records);
                TransferProgress(records, cancellationToken);

                RequireIdle(identities.Keys.Concat(identities.Values.Select(item => item.Id)));
                var recorded = records.ToDictionary(record => (record.UserId, record.OriginalId));
                var current = Snapshot(identities);
                if (current.Length != records.Length || current.Any(record =>
                    !recorded.TryGetValue((record.UserId, record.OriginalId), out var prior) || !EqualProgress(record.Data, prior.Data)))
                {
                    throw new InvalidOperationException("Original playback state changed during the migration.");
                }

                state.SetActive(layout, true);
                await ScanLibrary(cancellationToken).ConfigureAwait(false);
                VerifyCutover(layout);
                VerifyProgress(records);
            }
            catch
            {
                state.SetActive(layout, false);
                try
                {
                    if (Library().Locations.Contains(NativeLayoutState.LibraryPath, StringComparer.Ordinal))
                    {
                        library.RemoveMediaPath(name, NativeLayoutState.LibraryPath);
                    }
                }
                finally
                {
                    library.QueueLibraryScan();
                }

                throw;
            }

            await RemoveLegacyCollection(layout.FranchiseId).ConfigureAwait(false);
            log.LogInformation("Activated native franchise {FranchiseId} and verified {Count} saved playback records",
                layout.FranchiseId, records.Length);
        }
        finally
        {
            operation.Release();
        }
    }

    private (string Name, Guid Id, string[] Locations) Library()
    {
        var name = Plugin.Instance.Configuration.LibraryName;
        var folder = library.GetVirtualFolders().SingleOrDefault(folder => folder.Name == name);
        if (folder is null || folder.CollectionType != CollectionTypeOptions.tvshows || !Guid.TryParse(folder.ItemId, out var id))
        {
            throw new InvalidOperationException("The configured Jellyfin Shows library does not exist.");
        }

        return (name, id, folder.Locations);
    }

    private static void CheckLayout(NativeLayout layout, string franchiseId, string name)
    {
        if (layout.FranchiseId != franchiseId || layout.LibraryName != name || layout.Seasons.Length == 0
            || !NativeViewBuilder.IsBelow(layout.SeriesPath, NativeLayoutState.LibraryPath))
        {
            throw new InvalidOperationException("The prepared native layout does not match the guide and library.");
        }
    }

    private Dictionary<Guid, string> Originals(NativeLayout layout)
    {
        var result = new Dictionary<Guid, string>();
        var otherRoots = library.GetVirtualFolders().Where(folder => folder.Name != layout.LibraryName)
            .SelectMany(folder => folder.Locations).Distinct(StringComparer.Ordinal).ToArray();
        foreach (var season in layout.Seasons)
        {
            if (otherRoots.Any(root => Path.TrimEndingDirectorySeparator(root) == season.SourceFolder
                || NativeViewBuilder.IsBelow(season.SourceFolder, root)))
            {
                throw new InvalidOperationException("An original release folder is shared with another Jellyfin library.");
            }
            if (!NativeViewBuilder.StillCoversSource(season))
            {
                throw new InvalidOperationException("The source inventory changed after the native view was prepared.");
            }

            if (season.SourceSeasonId is Guid seasonId)
            {
                result.Add(seasonId, Path.GetDirectoryName(season.Videos[0].TargetPath)!);
            }

            foreach (var video in season.Videos)
            {
                if (library.GetItemById(video.SourceId) is not Episode episode || episode.Path != video.SourcePath
                    || episode.IndexNumber != video.Number || episode.IndexNumberEnd != video.End)
                {
                    throw new InvalidOperationException("The prepared layout no longer matches an original episode.");
                }
                result.Add(video.SourceId, video.TargetPath);
            }
        }

        return result;
    }

    private Series? FindGroup(NativeLayout layout) =>
        library.GetItemList(new InternalItemsQuery
        {
            IncludeItemTypes = [BaseItemKind.Series],
            CollapseBoxSetItems = false
        }).OfType<Series>().SingleOrDefault(item =>
            Path.TrimEndingDirectorySeparator(item.Path) == layout.SeriesPath);

    private async Task ScanLibrary(CancellationToken cancellationToken)
    {
        var scan = tasks.ScheduledTasks.Single(task => task.ScheduledTask.Key == "RefreshLibrary");
        while (scan.State != TaskState.Idle)
        {
            await Task.Delay(TimeSpan.FromMilliseconds(300), cancellationToken).ConfigureAwait(false);
        }

        var previous = scan.LastExecutionResult;
        await tasks.Execute(scan, new TaskOptions()).WaitAsync(cancellationToken).ConfigureAwait(false);
        if (scan.LastExecutionResult is not { Status: TaskCompletionStatus.Completed } completed
            || ReferenceEquals(previous, completed))
        {
            throw new InvalidOperationException("The Jellyfin library scan did not finish successfully.");
        }
    }

    private Dictionary<string, BaseItem> VerifyNative(NativeLayout layout)
    {
        var group = FindGroup(layout);
        if (group is null || group.Name != layout.Title)
        {
            throw new InvalidOperationException("Jellyfin did not scan the franchise as a native series with the expected title.");
        }

        var children = library.GetItemList(new InternalItemsQuery
        {
            ParentId = group.Id,
            Recursive = true,
            IncludeItemTypes = [BaseItemKind.Season, BaseItemKind.Episode],
            IsVirtualItem = false
        });
        var indexed = children.ToDictionary(item => item.Path, StringComparer.Ordinal);
        if (indexed.Count != layout.Seasons.Sum(season => season.Videos.Length + 1))
        {
            throw new InvalidOperationException($"Jellyfin indexed {children.Count} native items. The layout expects {layout.Seasons.Sum(season => season.Videos.Length + 1)}.");
        }
        foreach (var season in layout.Seasons)
        {
            var path = Path.GetDirectoryName(season.Videos[0].TargetPath)!;
            if (!indexed.TryGetValue(path, out var seasonItem) || seasonItem is not Season indexedSeason
                || indexedSeason.IndexNumber != season.Number || indexedSeason.Name != season.Title)
            {
                throw new InvalidOperationException("Jellyfin resolved a different native season.");
            }

            foreach (var video in season.Videos)
            {
                if (!indexed.TryGetValue(video.TargetPath, out var item) || item is not Episode episode
                    || episode.IndexNumber != video.Number || episode.ParentIndexNumber != season.Number
                    || (episode.IndexNumberEnd ?? episode.IndexNumber) != (video.End ?? video.Number))
                {
                    throw new InvalidOperationException("Jellyfin resolved a different native season or episode number.");
                }
            }
        }

        return indexed;
    }

    private bool HasOriginalReleases(NativeLayout layout)
    {
        var originals = layout.Seasons.Select(season => season.SourceFolder).ToHashSet(StringComparer.Ordinal);
        return library.GetItemList(new InternalItemsQuery
        {
            ParentId = Library().Id,
            IncludeItemTypes = [BaseItemKind.Series],
            CollapseBoxSetItems = false,
            Recursive = true
        }).Any(item => originals.Contains(item.Path));
    }

    private void VerifyCutover(NativeLayout layout)
    {
        VerifyNative(layout);
        if (HasOriginalReleases(layout))
        {
            throw new InvalidOperationException("The Anime library still lists an original release.");
        }
    }

    private void TransferProgress(IEnumerable<PlaybackRecord> records, CancellationToken cancellationToken)
    {
        foreach (var record in records)
        {
            cancellationToken.ThrowIfCancellationRequested();
            var (viewer, target) = PlaybackTarget(record);
            var existing = Capture(userData.GetUserData(viewer, target));
            if (HasHistory(existing) && !EqualProgress(existing, record.Data))
            {
                throw new InvalidOperationException("A native item already has different playback progress.");
            }

            userData.SaveUserData(viewer, target, record.Data, UserDataSaveReason.Import);
        }

        VerifyProgress(records);
    }

    private (User Viewer, BaseItem Item) PlaybackTarget(PlaybackRecord record) =>
        (users.GetUserById(record.UserId) ?? throw new InvalidOperationException("A Jellyfin account changed during the migration."),
         library.GetItemById(record.NativeId) ?? throw new InvalidOperationException("A native item changed during the migration."));

    private void VerifyProgress(IEnumerable<PlaybackRecord> records)
    {
        foreach (var record in records)
        {
            var (viewer, item) = PlaybackTarget(record);
            if (!EqualProgress(Capture(userData.GetUserData(viewer, item)), record.Data))
            {
                throw new InvalidOperationException("Jellyfin could not verify the transferred playback state.");
            }
        }
    }

    private PlaybackRecord[] Snapshot(IReadOnlyDictionary<Guid, BaseItem> identities)
    {
        var records = new List<PlaybackRecord>();
        foreach (var viewer in users.GetUsers())
        {
            foreach (var (originalId, native) in identities)
            {
                var original = library.GetItemById(originalId)
                    ?? throw new InvalidOperationException("An original item disappeared during the migration.");
                var value = Capture(userData.GetUserData(viewer, original));
                if (HasHistory(value))
                {
                    records.Add(new PlaybackRecord(viewer.Id, originalId, native.Id, value));
                }
            }
        }

        return records.ToArray();
    }

    private void RequireIdle(IEnumerable<Guid> ids)
    {
        var indexed = ids.ToHashSet();
        if (sessions.Sessions.Any(session => session.NowPlayingItem is { } item && indexed.Contains(item.Id)))
        {
            throw new InvalidOperationException("Stop playback in this franchise before moving its saved progress.");
        }
    }

    private static UpdateUserItemDataDto Capture(UserItemData? data) => new()
    {
        Played = data?.Played ?? false,
        PlaybackPositionTicks = data?.PlaybackPositionTicks ?? 0,
        PlayCount = data?.PlayCount ?? 0,
        LastPlayedDate = data?.LastPlayedDate,
        IsFavorite = data?.IsFavorite ?? false
    };

    private static bool HasHistory(UpdateUserItemDataDto data) =>
        data.Played == true || data.PlaybackPositionTicks > 0 || data.PlayCount > 0 || data.IsFavorite == true || data.LastPlayedDate is not null;

    private static bool EqualProgress(UpdateUserItemDataDto left, UpdateUserItemDataDto right) =>
        left.Played == right.Played && left.PlaybackPositionTicks == right.PlaybackPositionTicks
        && left.PlayCount == right.PlayCount && left.LastPlayedDate == right.LastPlayedDate && left.IsFavorite == right.IsFavorite;

    private static void SaveReceipt(PlaybackRecord[] records)
    {
        var path = Path.Combine(NativeLayoutState.Folder, "playback-migration.json");
        var pending = path + ".tmp";
        using (var stream = File.Create(pending))
        {
            if (!OperatingSystem.IsWindows())
            {
                File.SetUnixFileMode(pending, UnixFileMode.UserRead | UnixFileMode.UserWrite);
            }
            JsonSerializer.Serialize(stream, records);
            stream.Flush(flushToDisk: true);
        }
        File.Move(pending, path, true);
    }

    private async Task RemoveLegacyCollection(string franchiseId)
    {
        var legacy = library.GetItemList(new InternalItemsQuery { IncludeItemTypes = [BaseItemKind.BoxSet] })
            .OfType<BoxSet>().SingleOrDefault(item => item.ProviderIds.TryGetValue("RyokanFranchise", out var owned) && owned == franchiseId);
        if (legacy is null)
        {
            return;
        }

        var root = await collections.GetCollectionsFolder(false).ConfigureAwait(false);
        if (root is null || Path.GetDirectoryName(legacy.Path) != root.Path
            || !legacy.Path.EndsWith(" [boxset]", StringComparison.Ordinal))
        {
            throw new InvalidOperationException("The old pilot collection is outside Jellyfin's collections directory.");
        }

        var links = legacy.GetLinkedChildren().Select(item => item.Id).ToArray();
        if (links.Length > 0)
        {
            await collections.RemoveFromCollectionAsync(legacy.Id, links).ConfigureAwait(false);
        }
        if (legacy.GetLinkedChildren().Any())
        {
            throw new InvalidOperationException("The pilot collection still has media links.");
        }
        library.DeleteItem(legacy, new DeleteOptions { DeleteFileLocation = true });
    }
}
