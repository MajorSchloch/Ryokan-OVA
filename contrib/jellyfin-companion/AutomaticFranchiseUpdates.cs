using System.Threading.Channels;
using Jellyfin.Data.Events;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using MediaBrowser.Controller.Session;
using MediaBrowser.Model.Tasks;
using Microsoft.Extensions.Hosting;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

/// <summary>Observe targeted imports and scans. A periodic check also covers missed notifications.</summary>
public sealed class AutomaticFranchiseUpdates(ITaskManager tasks, ISessionManager sessions, ILibraryManager library, NativeFranchiseMigration migration,
    SeasonPosters posters, ILogger<AutomaticFranchiseUpdates> log) : BackgroundService
{
    internal static readonly TimeSpan CatchUpInterval = TimeSpan.FromMinutes(15);
    private readonly Channel<bool> changes = Channel.CreateBounded<bool>(
        new BoundedChannelOptions(1) { FullMode = BoundedChannelFullMode.DropWrite, SingleReader = true });

    protected override async Task ExecuteAsync(CancellationToken stoppingToken)
    {
        // A post-scan notification arrives too late to protect a dangling link.
        // Also listen for publication during a scan already in progress.
        FileSystemWatcher? watcher = null;
        string? sourceRoot = null;
        var watcherFailed = 0;
        var handoff = new object();
        void Protect(bool attaching = false)
        {
            lock (handoff)
            {
                if (stoppingToken.IsCancellationRequested) return;
                try
                {
                    migration.ProtectReplacements(attaching);
                }
                catch (Exception error)
                {
                    // This callback also runs inside Jellyfin's task dispatcher.
                    log.LogWarning(error, "Could not check replacements before indexing. Normal reconciliation will retry.");
                }
            }
        }

        void ScanStarting(object? sender, GenericEventArgs<IScheduledTaskWorker> args)
        {
            if (args.Argument.ScheduledTask.Key == "RefreshLibrary") Protect();
        }

        void SourceAdded(object? sender, ItemChangeEventArgs args)
        {
            // Targeted media updates can expose an original without completing
            // a library scan or changing the guide. Never react to our own links.
            if (args.Item is Episode episode && Volatile.Read(ref sourceRoot) is { } root
                && NativeViewBuilder.IsBelow(episode.Path, root))
                changes.Writer.TryWrite(true);
        }

        void GroupChanged(object? sender, ItemChangeEventArgs args)
        {
            // A targeted metadata refresh can change an episode's position
            // without a scan, a new ID or a new catalog. Coalesce the burst.
            if (args.Item is Episode or Season && args.Item.Path is { Length: > 0 } path
                && NativeViewBuilder.IsBelow(path, NativeLayoutState.LibraryPath))
            {
                migration.RequestOrderCheck();
                changes.Writer.TryWrite(true);
            }
        }

        void Published(object? sender, FileSystemEventArgs args)
        {
            Protect();
            migration.RequestOrderCheck();
            changes.Writer.TryWrite(true);
        }

        void WatchCatalog()
        {
            var root = migration.CatalogRoot();
            Volatile.Write(ref sourceRoot, root);
            if (Interlocked.Exchange(ref watcherFailed, 0) == 0 && root == watcher?.Path) return;
            watcher?.Dispose();
            watcher = null;
            if (root is null) return;
            var next = new FileSystemWatcher(root, FranchiseCatalog.FileName)
            {
                NotifyFilter = NotifyFilters.FileName
            };
            next.Created += Published;
            next.Renamed += Published;
            next.Error += (_, _) =>
            {
                Interlocked.Exchange(ref watcherFailed, 1);
                changes.Writer.TryWrite(true);
            };
            watcher = next;
            next.EnableRaisingEvents = true;
            Protect(attaching: true);
        }

        void ScanCompleted(object? sender, TaskCompletionEventArgs args)
        {
            if (args.Task.ScheduledTask.Key == "RefreshLibrary"
                && args.Result.Status is TaskCompletionStatus.Completed or TaskCompletionStatus.Cancelled)
            {
                migration.RequestOrderCheck();
                changes.Writer.TryWrite(true);
            }
        }

        // Stops during a pass always wake the worker. Between passes a
        // stop matters only if there was playback to defer work for.
        var retryOnStop = true;
        void PlaybackStopped(object? sender, EventArgs args)
        {
            if (Volatile.Read(ref retryOnStop)) changes.Writer.TryWrite(true);
        }
        void Wake() => changes.Writer.TryWrite(true);
        migration.Health.DecisionSubmitted += Wake;
        migration.RecheckRequested += Wake;
        library.ItemAdded += SourceAdded;
        library.ItemAdded += GroupChanged;
        library.ItemUpdated += GroupChanged;
        library.ItemRemoved += GroupChanged;
        sessions.PlaybackStopped += PlaybackStopped;
        tasks.TaskExecuting += ScanStarting;
        tasks.TaskCompleted += ScanCompleted;
        try
        {
            var folderWake = false;
            long until = 0;
            while (!stoppingToken.IsCancellationRequested)
            {
                await Task.Delay(TimeSpan.FromSeconds(5), stoppingToken).ConfigureAwait(false);
                Volatile.Write(ref retryOnStop, true);
                // A scan, publication or recovery request in the debounce
                // window always takes precedence over a timestamp hint.
                var foldersOnly = !changes.Reader.TryRead(out _) && folderWake && Environment.TickCount64 < until;
                folderWake = false;
                var partial = false;
                try
                {
                    partial = await migration.UpdateAutomatic(foldersOnly, stoppingToken).ConfigureAwait(false);
                    await migration.RefreshSeasonPosters(posters, stoppingToken).ConfigureAwait(false);
                    Volatile.Write(ref retryOnStop, !migration.Health.IsCaughtUp()
                        || sessions.Sessions.Any(s => s.NowPlayingItem is not null));
                }
                catch (Exception error) when (!stoppingToken.IsCancellationRequested)
                {
                    log.LogWarning(error, "Could not finish automatic franchise updates. The next check will retry.");
                }
                try
                {
                    // The initial automatic pass may have enrolled the library.
                    WatchCatalog();
                }
                catch (Exception error)
                {
                    watcher?.Dispose();
                    watcher = null;
                    log.LogWarning(error, "Cannot watch the catalog. Scan and periodic checks remain enabled.");
                }

                // Atomic replacements by external tools do not publish a catalog.
                // Keep one reader and an independent deadline for missed notifications.
                // A local check must never postpone the whole-library pass.
                if (!partial) until = Environment.TickCount64 + (long)CatchUpInterval.TotalMilliseconds;
                while (Environment.TickCount64 < until)
                {
                    using var next = CancellationTokenSource.CreateLinkedTokenSource(stoppingToken);
                    next.CancelAfter((int)Math.Clamp(until - Environment.TickCount64, 1, 12000));
                    try
                    {
                        await changes.Reader.ReadAsync(next.Token).ConfigureAwait(false);
                        break;
                    }
                    catch (OperationCanceledException) when (!stoppingToken.IsCancellationRequested)
                    {
                        if (Environment.TickCount64 < until && migration.SourceFoldersChanged(stoppingToken))
                        {
                            folderWake = true;
                            break;
                        }
                    }
                }
            }
        }
        finally
        {
            tasks.TaskExecuting -= ScanStarting;
            library.ItemAdded -= SourceAdded;
            library.ItemAdded -= GroupChanged;
            library.ItemUpdated -= GroupChanged;
            library.ItemRemoved -= GroupChanged;
            watcher?.Dispose();
            tasks.TaskCompleted -= ScanCompleted;
            migration.Health.DecisionSubmitted -= Wake;
            migration.RecheckRequested -= Wake;
            sessions.PlaybackStopped -= PlaybackStopped;
        }
    }
}
