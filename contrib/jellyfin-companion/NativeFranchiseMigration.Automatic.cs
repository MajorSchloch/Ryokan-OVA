using Jellyfin.Data.Enums;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Model.Tasks;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    private enum Availability { Current, Ready, Indexing, Playing }

    private readonly Dictionary<string, string> indexRequested = new(StringComparer.Ordinal);

    internal async Task UpdateAutomatic(CancellationToken token)
    {
        if (!await operation.WaitAsync(0, token).ConfigureAwait(false))
        {
            return;
        }
        try
        {
            if (File.Exists(MaintenanceJournal))
            {
                if (ScanRunning()) return;
                await RecoverMaintenance(token).ConfigureAwait(false);
                return;
            }
            if (File.Exists(StorylineJournal))
            {
                if (tasks.ScheduledTasks.Any(t => t.ScheduledTask.Key == "RefreshLibrary" && t.State != TaskState.Idle)) return;
                try
                {
                    await RestoreStoryline().ConfigureAwait(false);
                }
                catch (Exception error) when (error is InvalidOperationException or IOException or UnauthorizedAccessException)
                {
                    RecordAutomaticHolds([$"Storyline recovery: {error.Message}"]);
                }
                return;
            }
            NativeWatchChange? pendingWatch = null;
            if (File.Exists(WatchChangePath))
            {
                var working = FranchiseGuide.ReadJson<NativeWatchChange>(WatchChangePath, 16 * 1024 * 1024);
                pendingWatch = working;
                if (tasks.ScheduledTasks.Any(t => t.ScheduledTask.Key == "RefreshLibrary" && t.State != TaskState.Idle)) return;
                if (DateTime.UtcNow >= watchRecovery.Retry)
                {
                    try
                    {
                        await FinishWatchChange(working, token).ConfigureAwait(false);
                        watchRecovery = default;
                        if (!File.Exists(WatchChangePath)) pendingWatch = null;
                    }
                    catch (Exception error) when (error is InvalidOperationException or IOException or UnauthorizedAccessException)
                    {
                        watchRecovery = (DateTime.UtcNow + AutomaticFranchiseUpdates.CatchUpInterval,
                            $"{state.Find(working.SeriesPath)?.Layout.Title} (native TV): {error.Message}");
                        log.LogWarning("Native watch-order recovery needs another check: {Reason}", watchRecovery.Reason);
                    }
                }
            }
            if (!Plugin.Instance.Configuration.EnableAutomaticUpdates) return;
            var current = state.Registry();
            if (!current.Groups.Any(group => group.Guide is not null)
                && !(current.Groups.Length == 0 && File.Exists(CursorPath)))
            {
                return; // The administrator has not enrolled a library in franchise grouping yet.
            }
            var (name, id, locations) = Library();
            if (File.Exists(NativeLibraryPlan.PlanPath))
            {
                var pending = NativeLibraryPlan.Read();
                if (!pending.Automatic)
                {
                    return; // A manually prepared preview belongs to its operator.
                }
                if (File.Exists(NativeLibraryPlan.RollbackPath) || File.Exists(NativeLibraryPlan.ApplyingPath)
                    || pending.Id == current.Revision)
                {
                    await ActivateLibraryUnderLock(pending, token).ConfigureAwait(false);
                    return;
                }
                NativeLibraryPlan.Complete(); // An unstarted automatic preview must be rebuilt from current sources.
            }
            if (Plugin.Instance.Configuration.PreviewFranchiseIds is not { Length: 0 }
                || !locations.Contains(NativeLayoutState.LibraryPath, StringComparer.Ordinal)
                || NativeLibraryPlan.FindSource(locations) is not { } root
                || tasks.ScheduledTasks.Any(t => t.ScheduledTask.Key == "RefreshLibrary" && t.State != TaskState.Idle))
            {
                return;
            }

            var catalog = FranchiseCatalog.Read(Path.Combine(root, FranchiseCatalog.FileName), current);
            var scope = Plugin.Instance.Configuration.AutomaticFranchiseIds.ToHashSet(StringComparer.Ordinal);
            var candidates = SourceSeries(id, root);
            var indexed = candidates.ToLookup(item => item.Path, StringComparer.Ordinal);
            var playing = sessions.Sessions.Where(session => session.NowPlayingItem is not null)
                .Select(session => library.GetItemById(session.NowPlayingItem!.Id)?.Path).OfType<string>().ToArray();
            var ready = new List<string>();
            var needsScan = new Dictionary<string, string>(StringComparer.Ordinal);
            var held = new List<string>();
            if (watchRecovery.Reason is { } reason) held.Add(reason);
            if (pendingWatch is null && await MaintainSources(catalog, root, scope, indexed, held, token).ConfigureAwait(false))
            {
                RecordAutomaticHolds(held);
                return;
            }
            if (pendingWatch is null && await UpdateStorylines(catalog, root, scope, held, token).ConfigureAwait(false))
            {
                RecordAutomaticHolds(held);
                return;
            }
            foreach (var guide in catalog.Franchises.Where(g => scope.Count == 0 || scope.Contains(g.FranchiseId)
                || (g.ParentFranchiseId is { } parent && scope.Contains(parent))))
            {
                token.ThrowIfCancellationRequested();
                if (held.Any(issue => issue.StartsWith($"{guide.Title} ({guide.FranchiseId}): ", StringComparison.Ordinal))) continue;
                try
                {
                    var previous = NativeLibraryPlan.PreviousRegistration(guide, current, name);
                    if (pendingWatch is not null && previous?.Layout.SeriesPath == pendingWatch.SeriesPath) continue;
                    var availability = CheckAvailability(guide, previous, root, indexed, playing, out var inventory);
                    if (availability == Availability.Indexing)
                    {
                        if (indexRequested.GetValueOrDefault(guide.FranchiseId) != inventory)
                        {
                            needsScan.Add(guide.FranchiseId, inventory);
                        }
                    }
                    else
                    {
                        indexRequested.Remove(guide.FranchiseId);
                        if (availability == Availability.Ready)
                        {
                            ready.Add(guide.FranchiseId);
                        }
                    }
                }
                catch (Exception error) when (error is InvalidOperationException or IOException or UnauthorizedAccessException)
                {
                    held.Add($"{guide.Title} ({guide.FranchiseId}): {error.Message}");
                }
            }

            bool scanned = false;
            if (ready.Count > 0)
            {
                var plan = NativeLibraryPlan.Build(name, root, catalog, current, ready.ToArray(), candidates, library, log, automatic: true);
                held.AddRange(plan.Held);
                if (plan.Changes.Length == 0)
                {
                    NativeLibraryPlan.Complete();
                }
                else
                {
                    await ActivateLibraryUnderLock(plan, token).ConfigureAwait(false);
                    scanned = plan.Changes.Any(change => change.Moves.Length > 0);
                    log.LogInformation("Automatic franchise update checked {Titles}",
                        string.Join(", ", plan.Changes.Select(change => change.Next.Layout.Title)));
                }
            }
            if (needsScan.Count > 0)
            {
                if (!scanned)
                {
                    await ScanLibrary(token).ConfigureAwait(false);
                }
                foreach (var (franchise, inventory) in needsScan)
                {
                    indexRequested[franchise] = inventory;
                }
            }
            if (pendingWatch is null) await UpdateWatchOrder(catalog, held, token).ConfigureAwait(false);
            RecordAutomaticHolds(held);
        }
        finally
        {
            operation.Release();
        }
    }

    private Availability CheckAvailability(FranchiseGuide guide, NativeRegistration? previous, string root,
        ILookup<string, Series> indexed, string[] playing, out string inventory)
    {
        inventory = "";
        var releases = guide.Releases.Where(release => release.Alias is not null && release.SourceProviderId is not null)
            .ToDictionary(release => release.AniListId, release => Path.Combine(root, release.Alias!));
        var seasons = (previous?.Layout.Seasons ?? []).ToLookup(season => season.AniListId);
        if (seasons.Any(group => group.Any(season => releases.GetValueOrDefault(group.Key) != season.SourceFolder)))
        {
            throw new InvalidOperationException("The catalog changed an active release folder or identity.");
        }
        var available = new List<int>();
        var newFiles = false;
        var waitingForIndex = new List<string>();
        foreach (var (providerId, folder) in releases)
        {
            var saved = seasons[providerId].SelectMany(season => season.Videos).ToArray();
            if (!Directory.Exists(folder))
            {
                if (saved.Length != 0)
                {
                    throw new IOException("The registered source folder is unavailable. Check its mount.");
                }
                continue;
            }
            var files = NativeViewBuilder.SourceVideos(folder);
            if (saved.Any(video => !files.Contains(video.SourcePath) || !File.Exists(video.TargetPath)
                || new FileInfo(video.TargetPath).LinkTarget != video.SourcePath))
            {
                throw new InvalidOperationException("A registered video or its link changed. Verify the original mapping.");
            }
            if (files.Count == 0)
            {
                continue;
            }
            available.Add(providerId);
            if (files.Count == saved.Length)
            {
                continue;
            }
            newFiles = true;
            var sources = indexed[folder].ToArray();
            if (sources.Length > 1)
            {
                throw new InvalidOperationException("Jellyfin returned multiple original series for the same release folder.");
            }
            var indexedFiles = sources.Length == 0 ? [] : library.GetItemList(new InternalItemsQuery
                {
                    ParentId = sources[0].Id, Recursive = true, IsVirtualItem = false,
                    IncludeItemTypes = [BaseItemKind.Episode]
                }).Select(episode => episode.Path).ToArray();
            if (!files.SetEquals(indexedFiles))
            {
                // Request at most one successful source scan per outstanding file set.
                // A later ordinary scan can still resolve it without a fresh file notification.
                waitingForIndex.AddRange(files.Except(indexedFiles, StringComparer.Ordinal).Select(path => "+" + path));
                waitingForIndex.AddRange(indexedFiles.Except(files, StringComparer.Ordinal).Select(path => "-" + path));
            }
        }
        if (previous is null && (available.Count == 0 || available is [var only] && !guide.CanStartWith(only)))
        {
            return Availability.Current;
        }
        if (!newFiles && previous?.Guide is { } registered && SameGuide(registered, guide))
        {
            return Availability.Current;
        }
        if (playing.Any(path => (previous is not null && NativeViewBuilder.IsBelow(path, previous.Layout.SeriesPath))
            || releases.Values.Any(folder => NativeViewBuilder.IsBelow(path, folder))))
        {
            return Availability.Playing;
        }
        if (waitingForIndex.Count == 0)
        {
            return Availability.Ready;
        }
        inventory = string.Join('\0', waitingForIndex.Order(StringComparer.Ordinal));
        return Availability.Indexing;
    }

    private string[]? lastAutomaticHolds;

    private void RecordAutomaticHolds(List<string> held)
    {
        var reasons = held.Distinct(StringComparer.Ordinal).Order(StringComparer.Ordinal).ToArray();
        if (lastAutomaticHolds is not null && reasons.SequenceEqual(lastAutomaticHolds))
        {
            return;
        }
        NativeLayoutState.WriteJson(Path.Combine(NativeLayoutState.Folder, "automatic-review.json"), reasons);
        foreach (var reason in reasons.Except(lastAutomaticHolds ?? [], StringComparer.Ordinal))
        {
            log.LogWarning("Automatic franchise update held: {Reason}", reason);
        }
        lastAutomaticHolds = reasons;
    }
}
