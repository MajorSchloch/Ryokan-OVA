using Jellyfin.Data.Enums;
using Jellyfin.Database.Implementations.Enums;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Model.Tasks;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    private enum Availability { Current, Ready, Indexing, Playing }

    private readonly Dictionary<string, (string Inventory, DateTime Retry, int Attempts)> indexRequested = new(StringComparer.Ordinal);
    private readonly Dictionary<string, (DateTime Until, SyncProblem Problem, string Reason)> activationRetries = new(StringComparer.Ordinal);

    private bool IndexDue(string id, string inventory) =>
        !indexRequested.TryGetValue(id, out var previous) || previous.Inventory != inventory || DateTime.UtcNow >= previous.Retry;

    internal SyncHealth Health { get; } = new();

    internal async Task<bool> UpdateAutomatic(bool foldersOnly, CancellationToken token)
    {
        Health.Begin(Plugin.Instance.Configuration);
        var pass = new SyncPass();
        try
        {
            var result = await CheckAutomatic(pass, foldersOnly, token).ConfigureAwait(false);
            retryFolderCheck = result == SyncState.Busy && changedFolders.Count > 0;
            Health.Finish(pass, result);
        }
        catch (PlaybackWait wait)
        {
            pass.Report(wait.Layout.FranchiseId, wait.Layout.Title, SyncProblem.Playback);
            Health.Finish(pass, SyncState.WaitingForPlayback);
        }
        catch (Exception) when (!token.IsCancellationRequested)
        {
            pass.Report("", "Library check", SyncProblem.Check);
            Health.Finish(pass, SyncState.Failed);
            throw;
        }
        return pass.FoldersOnly;
    }

    private async Task<SyncState> CheckAutomatic(SyncPass pass, bool foldersOnly, CancellationToken token)
    {
        if (!await operation.WaitAsync(0, token).ConfigureAwait(false))
        {
            return SyncState.Busy;
        }
        Guid? before = null;
        try
        {
            LoadTrackChanges();
            if (File.Exists(MaintenanceJournal))
            {
                if (ScanRunning()) return SyncState.Scanning;
                await RecoverMaintenance(token).ConfigureAwait(false);
                return SyncState.Recovering;
            }
            if (File.Exists(StorylineJournal))
            {
                if (ScanRunning()) return SyncState.Scanning;
                try
                {
                    await RestoreStoryline().ConfigureAwait(false);
                }
                catch (Exception error) when (error is InvalidOperationException or IOException or UnauthorizedAccessException)
                {
                    pass.Report("", "Storyline recovery", SyncProblem.Recovery);
                    RecordAutomaticHolds([$"Storyline recovery: {error.Message}"]);
                }
                return SyncState.Recovering;
            }
            // A different group can start activation while an optional feature
            // waits for playback. Its rollback requires the exact registry
            // revision. Recover it before changing feature visibility again.
            var pending = File.Exists(NativeLibraryPlan.PlanPath) ? NativeLibraryPlan.Read() : null;
            var activating = pending is not null && (File.Exists(NativeLibraryPlan.RollbackPath)
                || File.Exists(NativeLibraryPlan.ApplyingPath) || pending.Id == state.Registry().Revision);
            NativeWatchChange? pendingWatch = null;
            bool watchWaitingForPlayback = false;
            if (!activating && File.Exists(WatchChangePath))
            {
                var working = FranchiseGuide.ReadJson<NativeWatchChange>(WatchChangePath, 16 * 1024 * 1024);
                pendingWatch = working;
                if (ScanRunning()) return SyncState.Scanning;
                if (DateTime.UtcNow >= watchRecovery.Retry)
                {
                    try
                    {
                        await FinishWatchChange(working, pass, token).ConfigureAwait(false);
                        watchRecovery = default;
                        if (!File.Exists(WatchChangePath)) pendingWatch = null;
                    }
                    catch (PlaybackWait wait)
                    {
                        // Keep this journal, but let unrelated groups accept new releases.
                        watchRecovery = default;
                        watchWaitingForPlayback = true;
                        pass.DeferPlayback(wait.Layout.FranchiseId, wait.Layout.Title, "Watch order");
                    }
                    catch (Exception error) when (error is InvalidOperationException or IOException or UnauthorizedAccessException)
                    {
                        watchRecovery = (DateTime.UtcNow + AutomaticFranchiseUpdates.CatchUpInterval,
                            $"{state.Find(working.SeriesPath)?.Layout.Title} (native TV): {error.Message}");
                        log.LogWarning("Native watch-order recovery needs another check: {Reason}", watchRecovery.Reason);
                    }
                }
            }
            if (!Plugin.Instance.Configuration.EnableAutomaticUpdates) return SyncState.Disabled;
            var current = state.Registry();
            before = current.Revision;
            pass.Registered = current.Groups.Length;
            if (!current.Groups.Any(group => group.Guide is not null)
                && !(current.Groups.Length == 0 && File.Exists(CursorPath)))
            {
                return SyncState.Setup; // The administrator has not enrolled a library in franchise grouping yet.
            }
            var (name, id, locations) = Library();
            if (pending is not null)
            {
                if (!pending.Automatic)
                {
                    return SyncState.Preview; // A manually prepared preview belongs to its operator.
                }
                if (activating)
                {
                    if (ScanRunning()) return SyncState.Scanning;
                    await ActivateLibraryUnderLock(pending, token, pass).ConfigureAwait(false);
                    return SyncState.Recovering;
                }
                NativeLibraryPlan.Complete(); // An unstarted automatic preview must be rebuilt from current sources.
            }
            if (Plugin.Instance.Configuration.PreviewFranchiseIds is not { Length: 0 }) return SyncState.Preview;
            if (!locations.Contains(NativeLayoutState.LibraryPath, StringComparer.Ordinal))
            {
                pass.Report("", name, SyncProblem.Library);
                return SyncState.Unavailable;
            }
            if (NativeLibraryPlan.FindSource(locations) is not { } root)
            {
                pass.Report("", name, SyncProblem.Catalog);
                return SyncState.Unavailable;
            }
            if (ScanRunning()) return SyncState.Scanning;

            var catalog = FranchiseCatalog.Read(Path.Combine(root, FranchiseCatalog.FileName), current);
            if (catalog.RetirementRevision is null or < 0) pass.Report("", name, SyncProblem.Export);
            var scope = Plugin.Instance.Configuration.AutomaticFranchiseIds.ToHashSet(StringComparer.Ordinal);
            // An unchanged group needs no query for the original series.
            var candidates = new Lazy<Series[]>(() => SourceSeries(id, root));
            var indexed = new Lazy<ILookup<string, Series>>(() =>
                candidates.Value.ToLookup(item => item.Path, StringComparer.Ordinal));
            var ready = new List<string>();
            var needsScan = new Dictionary<string, string>(StringComparer.Ordinal);
            var held = new List<string>();
            if (watchRecovery.Reason is { } reason)
            {
                held.Add(reason);
                pass.Report("", "Watch order recovery", SyncProblem.Recovery);
            }
            var cursors = Cursors();
            if (foldersOnly && pending is null && pendingWatch is null && held.Count == 0
                && TryCheckFolders(id, current, catalog, root, scope, indexed, cursors, pass, token))
            {
                await RefreshEpisodeDetails(id, root, candidates, scope, cursors, pass, token).ConfigureAwait(false);
                return SyncState.Checked;
            }
            if (pendingWatch is null && await MaintainSources(catalog, root, scope, indexed, cursors, held, needsScan, pass, token).ConfigureAwait(false))
            {
                RecordAutomaticHolds(held);
                pass.Registered = state.Registry().Groups.Length;
                return SyncState.Updating;
            }
            if (pendingWatch is null && await UpdateStorylines(catalog, root, scope, held, pass, token).ConfigureAwait(false))
            {
                RecordAutomaticHolds(held);
                pass.Registered = state.Registry().Groups.Length;
                return SyncState.Updating;
            }
            // Share the inventory with the order audit. Playback stops without
            // library changes only need the inexpensive ID query.
            var checkOrder = pendingWatch is null && catalog.RetirementRevision is >= 0
                && (Interlocked.Exchange(ref orderCheckRequested, 0) != 0 || DateTime.UtcNow >= nextOrderCheck);
            var query = new InternalItemsQuery
            {
                AncestorIds = [id], IsVirtualItem = false,
                GroupByPresentationUniqueKey = false, CollapseBoxSetItems = false,
                IncludeItemTypes = [BaseItemKind.Episode]
            };
            var episodes = new Lazy<Episode[]>(() =>
            {
                // Use Jellyfin's Play All sort for the stock queue. The ID-only
                // check on unrelated wake-ups doesn't need to sort anything.
                query.OrderBy = [(ItemSortBy.SortName, SortOrder.Ascending)];
                return library.GetItemList(query).OfType<Episode>().ToArray();
            });
            var episodeIds = new Lazy<HashSet<Guid>>(() => checkOrder
                ? episodes.Value.Select(item => item.Id).ToHashSet() : library.GetItemIds(query).ToHashSet());
            foreach (var guide in catalog.Franchises.Where(g => scope.Count == 0 || scope.Contains(g.FranchiseId)
                || (g.ParentFranchiseId is { } parent && scope.Contains(parent))))
            {
                token.ThrowIfCancellationRequested();
                if (pass.DeferredMaintenance.Contains(guide.FranchiseId)) continue;
                if (held.Any(issue => issue.StartsWith($"{guide.Title} ({guide.FranchiseId}): ", StringComparison.Ordinal))) continue;
                try
                {
                    var previous = NativeLibraryPlan.PreviousRegistration(guide, current, name);
                    if (pendingWatch is not null && previous?.Layout.SeriesPath == pendingWatch.SeriesPath) continue;
                    var availability = CheckAvailability(guide, previous, root, indexed, cursors, episodeIds, out var inventory);
                    if (availability == Availability.Current && pendingWatch is null && previous?.Guide is not null
                        && cursors.TryGetValue(previous.Layout.SeriesPath, out var cursor) && cursor.Revision == catalog.RetirementRevision)
                    {
                        RefreshSubtitles(previous, cursor, catalog, pass, token);
                        RestoreTracks(previous, cursor, pass);
                    }
                    if (availability == Availability.Playing) pass.DeferPlayback(guide, "Grouping releases");
                    if (availability == Availability.Indexing)
                    {
                        pass.Report(guide, SyncProblem.Indexing);
                        if (IndexDue(guide.FranchiseId, inventory))
                        {
                            needsScan.Add(guide.FranchiseId, inventory);
                        }
                    }
                    else if (availability != Availability.Playing)
                    {
                        indexRequested.Remove(guide.FranchiseId);
                        if (availability == Availability.Ready && activationRetries.TryGetValue(guide.FranchiseId, out var retry)
                            && retry.Until > DateTime.UtcNow)
                        {
                            pass.Report(guide, retry.Problem);
                            held.Add($"{guide.Title} ({guide.FranchiseId}): {retry.Reason}");
                            continue;
                        }
                        activationRetries.Remove(guide.FranchiseId);
                        if (availability == Availability.Ready) ready.Add(guide.FranchiseId);
                    }
                }
                catch (Exception error) when (error is InvalidOperationException or IOException or UnauthorizedAccessException)
                {
                    pass.Report(guide, error is MappingConflict conflict ? conflict.Problem
                        : error is InvalidOperationException ? SyncProblem.Source : SyncProblem.Storage);
                    held.Add($"{guide.Title} ({guide.FranchiseId}): {error.Message}");
                }
            }

            // Activation verifies the existing slots too. Repair proven drift
            // before a new episode can send an otherwise valid group to retry.
            if (pendingWatch is null && catalog.RetirementRevision is >= 0 && (checkOrder || ready.Count > 0))
            {
                if (ScanRunning()) { RequestOrderCheck(); return SyncState.Scanning; }
                var parents = library.GetItemList(new InternalItemsQuery
                {
                    AncestorIds = [id], IsVirtualItem = false, GroupByPresentationUniqueKey = false,
                    CollapseBoxSetItems = false, IncludeItemTypes = [BaseItemKind.Season]
                }).OfType<Season>();
                await AuditEpisodeOrder(episodes.Value, parents, root, catalog, cursors, scope, pass, token).ConfigureAwait(false);
                ready.RemoveAll(id => pass.Findings.Keys.Any(key => key.Id == id));
            }
            bool scanned = false;
            if (ready.Count > 0)
            {
                var plan = NativeLibraryPlan.Build(name, root, catalog, current, ready.ToArray(), candidates.Value, library, log, automatic: true, pass: pass);
                held.AddRange(plan.Held);
                if (plan.Changes.Length == 0)
                {
                    NativeLibraryPlan.Complete();
                }
                else
                {
                    await ActivateLibraryUnderLock(plan, token, pass).ConfigureAwait(false);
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
                    var previous = indexRequested.GetValueOrDefault(franchise);
                    var attempts = previous.Inventory == inventory ? Math.Min(5, previous.Attempts + 1) : 0;
                    var delay = AutomaticFranchiseUpdates.CatchUpInterval * (1 << attempts);
                    indexRequested[franchise] = (inventory, DateTime.UtcNow + delay, attempts);
                }
            }
            if (pendingWatch is null && !ScanRunning())
                await UpdateWatchOrder(catalog, scope, held, pass, token).ConfigureAwait(false);
            if (pendingWatch is null && !File.Exists(WatchChangePath) && !ScanRunning())
            {
                await RefreshSeriesTitles(catalog, root, scope, pass, token).ConfigureAwait(false);
                await RefreshFranchiseMetadata(catalog, root, scope, pass, token).ConfigureAwait(false);
                // Reuse only this pass's physical episode index on a quiet
                // audit. A scan, write or registry change needs a fresh read.
                var reuse = episodes.IsValueCreated && ready.Count == 0 && needsScan.Count == 0
                    && pass.Changes.Count == 0 && !scanned && current.Revision == state.Registry().Revision
                    && Volatile.Read(ref orderCheckRequested) == 0;
                await RefreshEpisodeDetails(id, root, candidates, scope, cursors, pass, token,
                    reuse ? episodes.Value : null).ConfigureAwait(false);
            }
            RecordAutomaticHolds(held);
            pass.Registered = state.Registry().Groups.Length;
            if (watchWaitingForPlayback) return SyncState.WaitingForPlayback;
            return File.Exists(WatchChangePath) ? SyncState.Recovering : SyncState.Checked;
        }
        finally
        {
            operation.Release();
            // Catalog-only activations can change the guide without emitting
            // a single Jellyfin item event. Never publish a pre-change verdict.
            if (before.HasValue && state.Registry().Revision != before.Value)
            {
                pass.Order = null;
                pass.LayoutChanged = true;
                RecheckAfterWrite();
            }
        }
    }

    private Availability CheckAvailability(FranchiseGuide guide, NativeRegistration? previous, string root,
        Lazy<ILookup<string, Series>> indexed, Dictionary<string, SourceCursor> cursors,
        Lazy<HashSet<Guid>> episodeIds, out string inventory)
    {
        inventory = "";
        var releases = guide.Releases.Where(release => release.Alias is not null && release.SourceProviderId is not null)
            .ToDictionary(release => release.AniListId, release => Path.Combine(root, release.Alias!));
        var seasons = (previous?.Layout.Seasons ?? []).ToLookup(season => season.AniListId);
        if (seasons.Any(group => group.Any(season => releases.GetValueOrDefault(group.Key) != season.SourceFolder)))
        {
            throw new MappingConflict("The catalog changed an active release folder or identity.");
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
            var sources = indexed.Value[folder].ToArray();
            if (sources.Length > 1)
            {
                throw new MappingConflict("Jellyfin returned multiple original series for the same release folder.");
            }
            var indexedFiles = sources.Length == 0 ? [] : library.GetItemList(new InternalItemsQuery
                {
                    ParentId = sources[0].Id, Recursive = true, IsVirtualItem = false,
                    IncludeItemTypes = [BaseItemKind.Episode]
                }).Select(episode => episode.Path).ToArray();
            if (!files.SetEquals(indexedFiles))
            {
                // Identical outstanding inventories share a scan and back off if it misses.
                waitingForIndex.AddRange(files.Except(indexedFiles, StringComparer.Ordinal).Select(path => "+" + path));
                waitingForIndex.AddRange(indexedFiles.Except(files, StringComparer.Ordinal).Select(path => "-" + path));
            }
        }
        if (previous is null && (available.Count == 0 || available is [var only] && !guide.CanStartWith(only)))
        {
            return Availability.Current;
        }
        if (previous is not null && cursors.TryGetValue(previous.Layout.SeriesPath, out var cursor))
        {
            foreach (var season in previous.Layout.Seasons)
            {
                // A bonus moved to Extras is intentionally absent from the episode index.
                if (previous.Features?.Any(feature => feature.ReleaseId == season.AniListId) == true) continue;
                foreach (var video in season.Videos)
                    if (cursor.Episodes.TryGetValue(video.TargetPath, out var savedId) && !episodeIds.Value.Contains(savedId))
                        waitingForIndex.Add("grouped:" + savedId.ToString("N"));
            }
        }
        if (waitingForIndex.Count == 0 && !newFiles && previous?.Guide is { } registered && SameGuide(registered, guide))
        {
            return Availability.Current;
        }
        if ((previous is not null && PlayingSeries(previous.Layout))
            || PlayingItems().Any(item => releases.Values.Any(folder => NativeViewBuilder.IsBelow(item.Path, folder))))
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
