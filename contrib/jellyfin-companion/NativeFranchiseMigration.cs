using System.Text.Json;
using System.Threading.Channels;
using Jellyfin.Data.Enums;
using Jellyfin.Database.Implementations.Entities;
using MediaBrowser.Controller.Collections;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.Movies;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Controller.Persistence;
using MediaBrowser.Controller.Session;
using MediaBrowser.Model.Configuration;
using MediaBrowser.Model.Dto;
using MediaBrowser.Model.Entities;
using MediaBrowser.Model.Tasks;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

internal sealed record PlaybackSource(string Path, int? Number, int? End, int? ParentNumber, bool IsEpisode)
{
    internal static PlaybackSource From(BaseItem item) => item switch
    {
        Episode episode => new(episode.Path, episode.IndexNumber, episode.IndexNumberEnd, episode.ParentIndexNumber, true),
        Season season => new(season.Path, season.IndexNumber, null, null, false),
        Video { ExtraType: not null } extra => new(extra.Path, null, null, null, false),
        _ => throw new InvalidOperationException("The original playback item is not a season or episode.")
    };
}

internal sealed record PlaybackRecord(Guid UserId, Guid OriginalId, Guid NativeId, UpdateUserItemDataDto Data, PlaybackSource? Source = null);
internal sealed record LibraryRollback(Guid PlanId, NativeRegistry Previous, bool RootWasAttached, bool RestorePlayback);

public sealed partial class NativeFranchiseMigration(
    ILibraryManager library, ILibraryMonitor monitor, IUserManager users, IUserDataManager userData, ISessionManager sessions,
    ICollectionManager collections, IMediaStreamRepository streams, ITaskManager tasks, NativeLayoutState state, ILogger<NativeFranchiseMigration> log)
{
    private readonly SemaphoreSlim operation = new(1);
    private sealed class PlaybackConflict(string path) : InvalidOperationException("A native item already has different playback progress.")
    {
        internal string Path { get; } = path;
    }

    public async Task Prepare(CancellationToken cancellationToken)
    {
        await operation.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            EnsureNoWatchOrderChange();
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
            EnsureNoWatchOrderChange();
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
                records = TransferSnapshot(identities, cancellationToken);
                state.SetActive(true);
                await ScanLibrary(cancellationToken).ConfigureAwait(false);
                VerifyCutover(layout);
                VerifyProgress(records);
            }
            catch
            {
                state.SetActive(false);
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

    public async Task PrepareLibrary(CancellationToken cancellationToken)
    {
        await operation.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            EnsureNoWatchOrderChange();
            var (name, id, locations) = Library();
            var source = NativeLibraryPlan.FindSource(locations)
                ?? throw new InvalidOperationException("The Anime library needs Ryokan's shared franchise catalog.");
            var plan = BuildLibraryPreview(name, id, source, Plugin.Instance.Configuration.PreviewFranchiseIds);
            log.LogInformation("Prepared {Franchises} native franchises with {Held} held for review. Preview: {File}",
                plan.Changes.Length, plan.Held.Length, NativeLibraryPlan.PlanPath);
        }
        finally
        {
            operation.Release();
        }
    }

    private Series[] SourceSeries(Guid id, string source) =>
        library.GetItemList(new InternalItemsQuery
        {
            ParentId = id,
            Recursive = true,
            CollapseBoxSetItems = false,
            GroupByPresentationUniqueKey = false,
            IncludeItemTypes = [BaseItemKind.Series]
        }).OfType<Series>().Where(item => NativeViewBuilder.IsBelow(item.Path, source)).ToArray();

    private NativeLibraryPlan BuildLibraryPreview(string name, Guid id, string source, string[] configuredIds,
        FranchiseChange[]? retry = null, bool automatic = false, SyncPass? pass = null)
    {
        var catalog = FranchiseCatalog.Read(Path.Combine(source, FranchiseCatalog.FileName), state.Registry());
        return NativeLibraryPlan.Build(name, source, catalog, state.Registry(), configuredIds, SourceSeries(id, source), library, log, retry, automatic, pass);
    }

    public async Task ActivateLibrary(CancellationToken cancellationToken)
    {
        await operation.WaitAsync(cancellationToken).ConfigureAwait(false);
        try
        {
            EnsureNoWatchOrderChange();
            await ActivateLibraryUnderLock(NativeLibraryPlan.Read(), cancellationToken).ConfigureAwait(false);
        }
        finally
        {
            operation.Release();
        }
    }

    private async Task ActivateLibraryUnderLock(NativeLibraryPlan plan, CancellationToken cancellationToken, SyncPass? pass = null)
    {
        var (name, id, locations) = Library();
        if (plan.LibraryName != name || !locations.Contains(plan.SourceRoot, StringComparer.Ordinal))
        {
            throw new InvalidOperationException("The prepared franchise catalog belongs to another library.");
        }
        var current = state.Registry();
        if (File.Exists(NativeLibraryPlan.RollbackPath))
        {
            var pending = FranchiseGuide.ReadJson<LibraryRollback>(NativeLibraryPlan.RollbackPath, 64 * 1024 * 1024);
            if (pending.PlanId != plan.Id || pending.Previous.Revision != plan.PreviousRevision
                || (current.Revision != plan.Id && current.Revision != plan.PreviousRevision))
            {
                throw new InvalidOperationException("The pending rollback belongs to another library preview.");
            }

            await RestoreLibrary(plan, pending, LibraryMoves(plan)).ConfigureAwait(false);
            if (plan.Automatic)
            {
                NativeLibraryPlan.Complete();
                log.LogWarning("Recovered the previous Anime library. Automatic updates will check it again.");
            }
            else
            {
                log.LogWarning("Recovered the previous Anime library. Run Activate again to apply the prepared preview.");
            }
            return;
        }
        if (current.Revision == plan.Id)
        {
            await VerifyLibraryCutover(plan, cancellationToken).ConfigureAwait(false);
            NativeLibraryPlan.Complete();
            return;
        }
        if (plan.PreviousRevision != current.Revision)
        {
            throw new InvalidOperationException("Prepare a fresh preview for the current library.");
        }
        VerifyActivationScope(plan);

        var deferred = await ApplyLibraryPlan(plan, locations, cancellationToken, pass).ConfigureAwait(false);
        if (deferred.Length == 0)
        {
            return;
        }

        cancellationToken.ThrowIfCancellationRequested();
        var updatedLibrary = Library();
        if (updatedLibrary.Id != id || updatedLibrary.Name != name || !updatedLibrary.Locations.Contains(plan.SourceRoot, StringComparer.Ordinal))
        {
            throw new InvalidOperationException("The Anime library changed before the franchise retry.");
        }

        var retry = BuildLibraryPreview(name, id, plan.SourceRoot, plan.PreviewFranchiseIds ?? [], deferred, plan.Automatic, pass);
        VerifyActivationScope(retry);
        log.LogInformation("Prepared a fresh preview for {Count} changed native franchises", retry.Changes.Length);
        foreach (var reason in retry.Held)
        {
            log.LogWarning("The franchise needs a new preview before activation. {Reason}", reason);
        }
        var stillChanging = await ApplyLibraryPlan(retry, updatedLibrary.Locations, cancellationToken, pass).ConfigureAwait(false);
        foreach (var change in stillChanging)
        {
            pass?.Report(change.Next.Layout.FranchiseId, change.Next.Layout.Title, SyncProblem.Indexing);
            log.LogWarning("Held native franchise {FranchiseId} because more videos appeared during its retry. Prepare a fresh preview.",
                change.Next.Layout.FranchiseId);
        }
    }

    private static void VerifyActivationScope(NativeLibraryPlan plan)
    {
        var configuration = Plugin.Instance.Configuration;
        if (plan.Automatic && (!configuration.EnableAutomaticUpdates || configuration.PreviewFranchiseIds is not { Length: 0 }))
        {
            throw new InvalidOperationException("The automatic update settings changed before activation.");
        }
        plan.VerifyScope(plan.Automatic ? configuration.AutomaticFranchiseIds : configuration.PreviewFranchiseIds);
    }

    private async Task<FranchiseChange[]> ApplyLibraryPlan(NativeLibraryPlan plan, string[] locations, CancellationToken cancellationToken, SyncPass? pass)
    {
        var current = state.Registry();
        CheckPlayback(plan.Changes);
        if (!plan.Changes.Any(change => change.Moves.Length > 0))
        {
            state.SaveRegistry(plan.Registry(current));
            NativeLibraryPlan.Complete();
            return [];
        }

        var groupMoves = plan.Changes.Select((change, index) => (Change: change, Moves: LibraryMoves(change, index)))
            .ToDictionary(entry => entry.Change, entry => entry.Moves);
        var moves = plan.Changes.SelectMany(change => groupMoves[change]).ToArray();
        var continued = File.Exists(NativeLibraryPlan.ApplyingPath);
        if (!continued && moves.Any(move => !Exists(move.From) || Exists(move.To)))
        {
            throw new InvalidOperationException("A prepared library path changed. Prepare a fresh preview.");
        }

        var accepted = plan.Changes.ToList();
        var deferred = new List<FranchiseChange>();
        var attached = locations.Contains(NativeLayoutState.LibraryPath, StringComparer.Ordinal);
        var rollback = new LibraryRollback(plan.Id, current, attached, RestorePlayback: false);
        File.WriteAllText(NativeLibraryPlan.ApplyingPath, plan.Id.ToString("N"));
        try
        {
            foreach (var move in moves)
            {
                cancellationToken.ThrowIfCancellationRequested();
                if (continued && !Exists(move.From) && Exists(move.To))
                {
                    continue;
                }
                MoveFile(move.From, move.To, move.Directory);
            }

            var beforeScan = ValidateOriginals(accepted, deferred, groupMoves);
            RequireIdle(beforeScan.Values.SelectMany(group => group.Keys));
            var attachedForPlan = !attached && beforeScan.Count > 0;
            if (attachedForPlan)
            {
                library.AddMediaPath(plan.LibraryName, new MediaPathInfo(NativeLayoutState.LibraryPath));
            }
            await ScanLibrary(cancellationToken).ConfigureAwait(false);

            // Staging can take minutes. A viewer may have opened the new
            // item since planning. Leave both views intact until they stop.
            CheckPlayback(accepted);
            var originals = ValidateOriginals(accepted, deferred, groupMoves);
            var indexed = originals.Keys.SelectMany(change => VerifyNative(change.Next.Layout))
                .ToDictionary(pair => pair.Key, pair => pair.Value, StringComparer.Ordinal);
            var identities = originals.Values.SelectMany(group => group).ToDictionary(pair => pair.Key, pair => indexed[pair.Value]);
            var records = TransferSnapshot(identities, cancellationToken, plan.Id);
            CheckPlayback(accepted);
            // A scan can remove the original Jellyfin items as soon as the registry becomes active.
            rollback = rollback with { RestorePlayback = true };
            NativeLayoutState.WriteJson(NativeLibraryPlan.RollbackPath, rollback);
            state.SaveRegistry(plan.Registry(current, accepted));
            DetachUnusedRoot();
            await ScanLibrary(cancellationToken).ConfigureAwait(false);

            while (accepted.Where(change => change.Moves.Length > 0 && NativeViewBuilder.HasNewSourceVideos(change.Next.Layout)).ToArray() is { Length: > 0 } changed)
            {
                // Re-expose the changed originals while keeping the verified groups in the library.
                var restoring = changed.SelectMany(change => originals[change].Keys).ToHashSet();
                var recovery = records.Where(record => restoring.Contains(record.OriginalId)).ToArray();
                CheckPlayback(changed);
                RequireIdle(restoring.Concat(restoring.Select(id => identities[id].Id)));
                VerifyProgress(recovery);
                foreach (var change in changed)
                {
                    Defer(change, accepted, deferred);
                }
                state.SaveRegistry(plan.Registry(current, accepted));
                ReverseMoves(changed.SelectMany(change => groupMoves[change]));
                DetachUnusedRoot();
                await ScanLibrary(cancellationToken).ConfigureAwait(false);
                if (restoring.Any(id => library.GetItemById(id) is null))
                {
                    throw new InvalidOperationException("Jellyfin did not restore an original item from the changed franchise.");
                }
                RestoreProgress(recovery);
            }

            VerifyLibraryCutover(accepted);
            var acceptedIds = accepted.Where(change => change.Moves.Length > 0).SelectMany(change => originals[change].Keys).ToHashSet();
            var verified = records.Where(record => acceptedIds.Contains(record.OriginalId)).ToArray();
            VerifyProgress(verified);
            cancellationToken.ThrowIfCancellationRequested();
            log.LogInformation("Activated {Franchises} native franchises and verified {Count} playback records",
                accepted.Count, verified.Length);

            void DetachUnusedRoot()
            {
                if (attachedForPlan && accepted.All(change => change.Moves.Length == 0))
                {
                    library.RemoveMediaPath(plan.LibraryName, NativeLayoutState.LibraryPath);
                    attachedForPlan = false;
                }
            }
        }
        catch (PlaybackWait)
        {
            // The preview may go stale while a viewer watches. Restore
            // first, then plan again from current scope and sources.
            NativeLayoutState.WriteJson(NativeLibraryPlan.RollbackPath, rollback);
            throw;
        }
        catch (Exception activationError)
        {
            try
            {
                await RestoreLibrary(plan, rollback, moves).ConfigureAwait(false);
            }
            catch (Exception recoveryError) when (recoveryError is not PlaybackWait)
            {
                throw new InvalidOperationException("Anime library recovery is incomplete. Run Activate again to resume it.",
                    new AggregateException(activationError, recoveryError));
            }
            // Rollback scans also wake the worker. Don't repeat a failed
            // activation on every wake or block an unrelated group on retry.
            if (plan.Automatic && activationError is not OperationCanceledException)
            {
                foreach (var change in plan.Changes)
                {
                    if (activationError is PlaybackConflict conflict
                        && !NativeViewBuilder.IsBelow(conflict.Path, change.Next.Layout.SeriesPath)) continue;
                    var problem = activationError is PlaybackConflict ? SyncProblem.History : SyncProblem.Activation;
                    activationRetries[change.Next.Guide!.FranchiseId] =
                        (DateTime.UtcNow + AutomaticFranchiseUpdates.CatchUpInterval, problem, activationError.Message);
                }
            }
            throw;
        }

        RememberActivated(plan, accepted);
        NativeLibraryPlan.Complete();
        if (pass is not null)
            foreach (var change in accepted.Where(c => c.Moves.Length > 0))
                pass.Record(change.Next.Guide!, SyncAction.Added, change.Next.Layout.Seasons.Sum(s => s.Videos.Length)
                    - (change.Previous?.Layout.Seasons.Sum(s => s.Videos.Length) ?? 0));
        return deferred.ToArray();
    }

    private Dictionary<FranchiseChange, Dictionary<Guid, string>> ValidateOriginals(
        List<FranchiseChange> accepted, List<FranchiseChange> deferred,
        Dictionary<FranchiseChange, (string From, string To, bool Directory)[]> groupMoves)
    {
        var originals = new Dictionary<FranchiseChange, Dictionary<Guid, string>>();
        foreach (var change in accepted.Where(change => change.Moves.Length > 0).ToArray())
        {
            if (!NativeViewBuilder.HasNewSourceVideos(change.Next.Layout))
            {
                try
                {
                    originals.Add(change, Originals(change.Next.Layout, change.Previous?.Layout));
                    continue;
                }
                catch (InvalidOperationException) when (NativeViewBuilder.HasNewSourceVideos(change.Next.Layout))
                {
                    // The source can gain a file between inventory checks.
                }
            }
            CheckPlayback(change.Next.Layout);
            Defer(change, accepted, deferred);
            ReverseMoves(groupMoves[change]);
        }
        return originals;
    }

    private void Defer(FranchiseChange change, List<FranchiseChange> accepted, List<FranchiseChange> deferred)
    {
        accepted.Remove(change);
        deferred.Add(change);
        log.LogInformation("Deferred native franchise {FranchiseId} because new videos appeared in its original release folders",
            change.Next.Layout.FranchiseId);
    }

    private async Task RestoreLibrary(NativeLibraryPlan plan, LibraryRollback rollback,
        (string From, string To, bool Directory)[] moves)
    {
        NativeLayoutState.WriteJson(NativeLibraryPlan.RollbackPath, rollback);
        CheckPlayback(plan.Changes);
        state.SaveRegistry(rollback.Previous);
        if (!rollback.RootWasAttached && Library().Locations.Contains(NativeLayoutState.LibraryPath, StringComparer.Ordinal))
        {
            library.RemoveMediaPath(plan.LibraryName, NativeLayoutState.LibraryPath);
        }

        CheckPlayback(plan.Changes);
        ReverseMoves(moves);

        // Recovery must finish even if the caller stopped the activation task.
        await ScanLibrary(CancellationToken.None).ConfigureAwait(false);
        if (rollback.RestorePlayback)
        {
            CheckPlayback(plan.Changes);
            var records = FranchiseGuide.ReadJson<PlaybackRecord[]>(PlaybackPath(plan.Id), 64 * 1024 * 1024);
            RestoreProgress(records);
        }

        File.Delete(NativeLibraryPlan.ApplyingPath);
        File.Delete(NativeLibraryPlan.RollbackPath);
    }

    private static (string From, string To, bool Directory)[] LibraryMoves(NativeLibraryPlan plan) =>
        plan.Changes.SelectMany(LibraryMoves).ToArray();

    private static (string From, string To, bool Directory)[] LibraryMoves(FranchiseChange change, int index) =>
        change.Moves.Select(move =>
        {
            var stage = NativeLibraryPlan.GroupPath(NativeLayoutState.PreviewPath, index);
            var target = change.Next.Layout.SeriesPath;
            var from = Path.GetFullPath(Path.Combine(stage, move.RelativePath));
            var to = Path.GetFullPath(Path.Combine(target, move.RelativePath));
            var whole = move.Directory && move.RelativePath.Length == 0 && change.Previous is null;
            if (!NativeViewBuilder.IsBelow(target, NativeLayoutState.LibraryPath)
                || (!whole && (!NativeViewBuilder.IsBelow(from, stage) || !NativeViewBuilder.IsBelow(to, target))))
            {
                throw new InvalidOperationException("A prepared move is outside the native franchise view.");
            }
            return (from, to, move.Directory);
        }).ToArray();

    private static void ReverseMoves(IEnumerable<(string From, string To, bool Directory)> moves)
    {
        foreach (var move in moves.Reverse())
        {
            if (!Exists(move.From) && Exists(move.To))
            {
                MoveFile(move.To, move.From, move.Directory);
            }
        }
    }

    private static bool Exists(string path) =>
        File.Exists(path) || Directory.Exists(path) || new FileInfo(path).LinkTarget is not null;

    private static void MoveFile(string from, string to, bool directory)
    {
        Directory.CreateDirectory(Path.GetDirectoryName(to)!);
        if (directory)
        {
            Directory.Move(from, to);
        }
        else
        {
            File.Move(from, to);
        }
    }

    private async Task VerifyLibraryCutover(NativeLibraryPlan plan, CancellationToken cancellationToken)
    {
        await ScanLibrary(cancellationToken).ConfigureAwait(false);
        VerifyLibraryCutover(plan.Changes);
    }

    private void VerifyLibraryCutover(IEnumerable<FranchiseChange> changes)
    {
        foreach (var change in changes.Where(change => change.Moves.Length > 0))
        {
            VerifyNative(change.Next.Layout);
            if (HasOriginalReleases(change.Next.Layout, ChangedSeasons(change.Next.Layout, change.Previous?.Layout)))
            {
                throw new InvalidOperationException("The Anime library still lists an original release.");
            }
        }
    }

    private PlaybackRecord[] TransferSnapshot(Dictionary<Guid, BaseItem> identities, CancellationToken cancellationToken, Guid? batch = null,
        IReadOnlyDictionary<(Guid Viewer, Guid Target), UpdateUserItemDataDto>? priorTransfer = null)
    {
        RequireIdle(identities.Keys.Concat(identities.Values.Select(item => item.Id)));
        var records = Snapshot(identities, includeEmpty: priorTransfer is not null);
        var path = batch is Guid id ? PlaybackPath(id) : null;
        SaveReceipt(records, path);
        TransferProgress(records, cancellationToken, priorTransfer);
        RequireIdle(identities.Keys.Concat(identities.Values.Select(item => item.Id)));
        var recorded = records.ToDictionary(record => (record.UserId, record.OriginalId));
        var current = Snapshot(identities, includeEmpty: priorTransfer is not null);
        if (current.Length != records.Length || current.Any(record =>
            !recorded.TryGetValue((record.UserId, record.OriginalId), out var prior) || !EqualProgress(record.Data, prior.Data)))
        {
            throw new InvalidOperationException("Original playback state changed during the migration.");
        }

        return records;
    }

    private static string PlaybackPath(Guid id) =>
        Path.Combine(NativeLayoutState.Folder, "playback", id.ToString("N") + ".json");

    private static IEnumerable<NativeSeason> ChangedSeasons(NativeLayout layout, NativeLayout? previous)
    {
        var counts = previous?.Seasons.ToDictionary(season => season.Number, season => season.Videos.Length) ?? [];
        return layout.Seasons.Where(season => counts.GetValueOrDefault(season.Number) != season.Videos.Length);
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

    private Dictionary<Guid, string> Originals(NativeLayout layout, NativeLayout? previous = null)
    {
        var result = new Dictionary<Guid, string>();
        var otherRoots = library.GetVirtualFolders().Where(folder => folder.Name != layout.LibraryName)
            .SelectMany(folder => folder.Locations).Distinct(StringComparer.Ordinal).ToArray();
        var priorSeasons = previous?.Seasons.Select(season => season.Number).ToHashSet() ?? [];
        var priorPaths = previous?.Seasons.SelectMany(season => season.Videos).Select(video => video.TargetPath)
            .ToHashSet(StringComparer.Ordinal) ?? [];
        var changed = ChangedSeasons(layout, previous).ToArray();
        var sources = layout.Seasons.ToLookup(season => season.SourceFolder, StringComparer.Ordinal);
        foreach (var folder in changed.Select(season => season.SourceFolder).Distinct(StringComparer.Ordinal))
        {
            if (otherRoots.Any(root => Path.TrimEndingDirectorySeparator(root) == folder
                || NativeViewBuilder.IsBelow(folder, root)))
            {
                throw new InvalidOperationException("An original release folder is shared with another Jellyfin library.");
            }
            if (!NativeViewBuilder.StillCoversSource(folder, sources[folder]))
            {
                throw new InvalidOperationException("The source inventory changed after the native view was prepared.");
            }
        }

        foreach (var season in changed)
        {
            if (!priorSeasons.Contains(season.Number) && season.SourceSeasonId is Guid seasonId)
            {
                result.Add(seasonId, Path.GetDirectoryName(season.Videos[0].TargetPath)!);
            }

            foreach (var video in season.Videos.Where(video => !priorPaths.Contains(video.TargetPath)))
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
            GroupByPresentationUniqueKey = false,
            CollapseBoxSetItems = false
        }).OfType<Series>().SingleOrDefault(item =>
            Path.TrimEndingDirectorySeparator(item.Path) == layout.SeriesPath);

    private async Task ScanLibrary(CancellationToken cancellationToken)
    {
        var scan = tasks.ScheduledTasks.Single(task => task.ScheduledTask.Key == "RefreshLibrary");
        var requestedAt = DateTime.UtcNow;
        var results = Channel.CreateUnbounded<TaskResult>(new UnboundedChannelOptions { SingleReader = true });

        void ScanCompleted(object? sender, TaskCompletionEventArgs args)
        {
            if (ReferenceEquals(args.Task, scan) && args.Result.StartTimeUtc >= requestedAt)
            {
                results.Writer.TryWrite(args.Result);
            }
        }

        tasks.TaskCompleted += ScanCompleted;
        try
        {
            cancellationToken.ThrowIfCancellationRequested();
            // Jellyfin replaces a running scan when a client requests a library refresh.
            tasks.QueueScheduledTask(scan.ScheduledTask, new TaskOptions());
            using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
            timeout.CancelAfter(TimeSpan.FromHours(4));
            var result = await results.Reader.ReadAsync(timeout.Token).ConfigureAwait(false);
            while (result.Status == TaskCompletionStatus.Cancelled)
            {
                // Allow the scheduler to start a queued successor. A plain
                // cancellation must release the worker for rollback and retry.
                await Task.Delay(TimeSpan.FromSeconds(2), timeout.Token).ConfigureAwait(false);
                if (scan.State == TaskState.Idle && !results.Reader.TryPeek(out _))
                    throw new OperationCanceledException("The Jellyfin library scan was cancelled without a successor.");
                result = await results.Reader.ReadAsync(timeout.Token).ConfigureAwait(false);
            }
            if (result.Status != TaskCompletionStatus.Completed)
            {
                throw new InvalidOperationException($"The Jellyfin library scan ended with status {result.Status}.");
            }
            cancellationToken.ThrowIfCancellationRequested();
        }
        finally
        {
            tasks.TaskCompleted -= ScanCompleted;
        }
    }

    private Dictionary<string, BaseItem> VerifyNative(NativeLayout layout, Series? group = null)
    {
        group ??= FindGroup(layout);
        var registration = state.Find(layout.SeriesPath);
        if (group is null || (group.Name != layout.Title && (registration?.Layout.FranchiseId != layout.FranchiseId
            || registration.CorrectedTitle is null || group.Name != registration.CorrectedTitle)))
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
        var features = (state.Find(layout.SeriesPath)?.Features ?? []).ToDictionary(feature => feature.ReleaseId);
        var normal = layout.Seasons.Where(season => !features.ContainsKey(season.AniListId)).ToArray();
        var expected = normal.Sum(season => season.Videos.Length + 1);
        if (indexed.Count != expected)
        {
            throw new InvalidOperationException($"Jellyfin indexed {children.Count} native items. The layout expects {expected}.");
        }
        foreach (var feature in features.Values)
        {
            var extra = GetFeature(group, feature);
            if (indexed.ContainsKey(feature.EpisodePath) || !File.Exists(feature.ExtraPath)
                || new FileInfo(feature.ExtraPath).LinkTarget != feature.EpisodePath)
                throw new InvalidOperationException("The optional release has an unexpected native item or file.");
            indexed.Add(feature.EpisodePath, extra);
        }
        foreach (var season in normal)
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

    private bool HasOriginalReleases(NativeLayout layout, IEnumerable<NativeSeason>? seasons = null)
    {
        var originals = (seasons ?? layout.Seasons).Select(season => season.SourceFolder).ToHashSet(StringComparer.Ordinal);
        return library.GetItemList(new InternalItemsQuery
        {
            ParentId = Library().Id,
            IncludeItemTypes = [BaseItemKind.Series],
            GroupByPresentationUniqueKey = false,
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

    private void TransferProgress(IEnumerable<PlaybackRecord> records, CancellationToken cancellationToken,
        IReadOnlyDictionary<(Guid Viewer, Guid Target), UpdateUserItemDataDto>? priorTransfer = null, bool requireBaseline = false)
    {
        void CheckTarget(PlaybackRecord record, User viewer, BaseItem target)
        {
            var existing = Capture(userData.GetUserData(viewer, target));
            if ((requireBaseline || (HasHistory(existing) && !EqualProgress(existing, record.Data)))
                && !(priorTransfer?.TryGetValue((record.UserId, record.NativeId), out var baseline) == true && EqualProgress(existing, baseline)))
            {
                throw new PlaybackConflict(target.Path);
            }
        }

        // Check every viewer before the first write. Also recheck each row
        // at the point of use in case progress changed during the preflight.
        foreach (var record in records)
        {
            cancellationToken.ThrowIfCancellationRequested();
            var (viewer, target) = PlaybackTarget(record);
            CheckTarget(record, viewer, target);
        }
        foreach (var record in records)
        {
            cancellationToken.ThrowIfCancellationRequested();
            var (viewer, target) = PlaybackTarget(record);
            CheckTarget(record, viewer, target);
            RequireIdle([record.OriginalId, record.NativeId]);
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

    private void RestoreProgress(PlaybackRecord[] records)
    {
        RequireIdle(records.Select(record => record.OriginalId));
        var unresolved = 0;
        foreach (var record in records)
        {
            var viewer = users.GetUserById(record.UserId);
            var original = library.GetItemById(record.OriginalId);
            if (viewer is null || original is not (Season or Episode or Video { ExtraType: not null }) || record.Source is null
                || PlaybackSource.From(original) != record.Source)
            {
                unresolved++;
                continue;
            }

            var existing = Capture(userData.GetUserData(viewer, original));
            if (EqualProgress(existing, record.Data))
            {
                continue;
            }
            if (HasHistory(existing))
            {
                unresolved++;
                continue;
            }

            RequireIdle([record.OriginalId, record.NativeId]);
            userData.SaveUserData(viewer, original, record.Data, UserDataSaveReason.Import);
            if (!EqualProgress(Capture(userData.GetUserData(viewer, original)), record.Data))
            {
                unresolved++;
            }
        }

        if (unresolved > 0)
        {
            throw new InvalidOperationException($"Could not restore {unresolved} original playback records. The saved receipt is still available.");
        }
        log.LogInformation("Verified {Count} original playback records after restoring the Anime library", records.Length);
    }

    private PlaybackRecord[] Snapshot(IReadOnlyDictionary<Guid, BaseItem> identities, bool includeEmpty = false)
    {
        var records = new List<PlaybackRecord>();
        foreach (var viewer in users.GetUsers())
        {
            foreach (var (originalId, native) in identities)
            {
                var original = library.GetItemById(originalId)
                    ?? throw new InvalidOperationException("An original item disappeared during the migration.");
                var value = Capture(userData.GetUserData(viewer, original));
                if (includeEmpty || HasHistory(value))
                {
                    records.Add(new PlaybackRecord(viewer.Id, originalId, native.Id, value, PlaybackSource.From(original)));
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

    private static void SaveReceipt(PlaybackRecord[] records, string? path = null)
    {
        path ??= Path.Combine(NativeLayoutState.Folder, "playback-migration.json");
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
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
