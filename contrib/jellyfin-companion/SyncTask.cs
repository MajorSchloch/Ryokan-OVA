using MediaBrowser.Model.Tasks;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed class SyncTask(NativeFranchiseMigration migration) : IScheduledTask
{
    public string Name => "Prepare Ryokan native franchise";
    public string Key => "RyokanCompanionSync";
    public string Description => "Build a linked preview of one native anime series.";
    public string Category => "Ryokan Companion";
    public IEnumerable<TaskTriggerInfo> GetDefaultTriggers() => [];

    public async Task ExecuteAsync(IProgress<double> progress, CancellationToken cancellationToken)
    {
        await migration.Prepare(cancellationToken).ConfigureAwait(false);
        progress.Report(100);
    }
}

public sealed class ActivateNativeTask(NativeFranchiseMigration migration) : IScheduledTask
{
    public string Name => "Activate Ryokan native franchise";
    public string Key => "RyokanCompanionActivate";
    public string Description => "Show the prepared franchise in Anime and transfer saved playback progress.";
    public string Category => "Ryokan Companion";
    public IEnumerable<TaskTriggerInfo> GetDefaultTriggers() => [];

    public async Task ExecuteAsync(IProgress<double> progress, CancellationToken cancellationToken)
    {
        await migration.Activate(cancellationToken).ConfigureAwait(false);
        progress.Report(100);
    }
}
