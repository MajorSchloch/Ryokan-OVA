using System.Threading.Channels;
using Jellyfin.Data.Events;
using MediaBrowser.Controller.Session;
using MediaBrowser.Model.Tasks;
using Microsoft.Extensions.Hosting;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

/// <summary>Ryokan requests a Jellyfin scan after import. A periodic check also covers missed notifications.</summary>
public sealed class AutomaticFranchiseUpdates(ITaskManager tasks, ISessionManager sessions, NativeFranchiseMigration migration,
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
        var watcherFailed = 0;
        var handoff = new object();
        void Protect()
        {
            lock (handoff)
            {
                if (stoppingToken.IsCancellationRequested) return;
                try
                {
                    migration.ProtectReplacements();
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

        void WatchCatalog()
        {
            var root = migration.CatalogRoot();
            if (Interlocked.Exchange(ref watcherFailed, 0) == 0 && root == watcher?.Path) return;
            watcher?.Dispose();
            watcher = null;
            if (root is null) return;
            var next = new FileSystemWatcher(root, FranchiseCatalog.FileName)
            {
                NotifyFilter = NotifyFilters.FileName
            };
            next.Created += (_, _) => Protect();
            next.Renamed += (_, _) => Protect();
            next.Error += (_, _) =>
            {
                Interlocked.Exchange(ref watcherFailed, 1);
                changes.Writer.TryWrite(true);
            };
            watcher = next;
            next.EnableRaisingEvents = true;
            Protect();
        }

        void ScanCompleted(object? sender, TaskCompletionEventArgs args)
        {
            if (args.Task.ScheduledTask.Key == "RefreshLibrary" && args.Result.Status == TaskCompletionStatus.Completed)
            {
                changes.Writer.TryWrite(true);
            }
        }

        void PlaybackStopped(object? sender, EventArgs args) => changes.Writer.TryWrite(true);
        void DecisionSubmitted() => changes.Writer.TryWrite(true);
        migration.Health.DecisionSubmitted += DecisionSubmitted;
        sessions.PlaybackStopped += PlaybackStopped;
        tasks.TaskExecuting += ScanStarting;
        tasks.TaskCompleted += ScanCompleted;
        try
        {
            while (!stoppingToken.IsCancellationRequested)
            {
                await Task.Delay(TimeSpan.FromSeconds(5), stoppingToken).ConfigureAwait(false);
                changes.Reader.TryRead(out _);
                try
                {
                    await migration.UpdateAutomatic(stoppingToken).ConfigureAwait(false);
                    await migration.RefreshSeasonPosters(posters, stoppingToken).ConfigureAwait(false);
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

                using var next = CancellationTokenSource.CreateLinkedTokenSource(stoppingToken);
                next.CancelAfter(CatchUpInterval);
                try
                {
                    await changes.Reader.ReadAsync(next.Token).ConfigureAwait(false);
                }
                catch (OperationCanceledException) when (!stoppingToken.IsCancellationRequested)
                {
                    // The periodic inventory check is due.
                }
            }
        }
        finally
        {
            tasks.TaskExecuting -= ScanStarting;
            watcher?.Dispose();
            tasks.TaskCompleted -= ScanCompleted;
            migration.Health.DecisionSubmitted -= DecisionSubmitted;
            sessions.PlaybackStopped -= PlaybackStopped;
        }
    }
}
