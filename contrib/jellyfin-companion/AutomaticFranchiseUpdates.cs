using System.Threading.Channels;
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
            tasks.TaskCompleted -= ScanCompleted;
            migration.Health.DecisionSubmitted -= DecisionSubmitted;
            sessions.PlaybackStopped -= PlaybackStopped;
        }
    }
}
