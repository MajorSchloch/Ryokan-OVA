using MediaBrowser.Model.Tasks;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed class SyncTask(FranchiseLibrary library) : IScheduledTask
{
    public string Name => "Sync Ryokan franchise collection";
    public string Key => "RyokanCompanionSync";
    public string Description => "Connect the franchise guide to existing Jellyfin items.";
    public string Category => "Ryokan Companion";
    public IEnumerable<TaskTriggerInfo> GetDefaultTriggers() => [];

    public async Task ExecuteAsync(IProgress<double> progress, CancellationToken cancellationToken)
    {
        await library.Sync(cancellationToken).ConfigureAwait(false);
        progress.Report(100);
    }
}
