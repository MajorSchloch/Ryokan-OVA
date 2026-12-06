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

public sealed class PrepareLibraryTask(NativeFranchiseMigration migration) : IScheduledTask
{
    public string Name => "Prepare Ryokan anime library groups";
    public string Key => "RyokanCompanionPrepareLibrary";
    public string Description => "Preview native Jellyfin series for franchises in the Ryokan catalog.";
    public string Category => "Ryokan Companion";
    public IEnumerable<TaskTriggerInfo> GetDefaultTriggers() => [];

    public async Task ExecuteAsync(IProgress<double> progress, CancellationToken cancellationToken)
    {
        await migration.PrepareLibrary(cancellationToken).ConfigureAwait(false);
        progress.Report(100);
    }
}

public sealed class ActivateLibraryTask(NativeFranchiseMigration migration) : IScheduledTask
{
    public string Name => "Activate Ryokan anime library groups";
    public string Key => "RyokanCompanionActivateLibrary";
    public string Description => "Apply the prepared groups and transfer Jellyfin playback progress.";
    public string Category => "Ryokan Companion";
    public IEnumerable<TaskTriggerInfo> GetDefaultTriggers() => [];

    public async Task ExecuteAsync(IProgress<double> progress, CancellationToken cancellationToken)
    {
        await migration.ActivateLibrary(cancellationToken).ConfigureAwait(false);
        progress.Report(100);
    }
}
