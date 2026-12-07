using System.Text.Json;
using MediaBrowser.Common.Plugins;
using MediaBrowser.Controller.Library;

namespace RyokanCompanion.Testing;

public sealed class ScanGatePlugin : BasePlugin
{
    public override Guid Id => new("4d37e282-6d43-45ae-ad3d-c4ce8e40eb8f");
    public override string Name => "Ryokan cutover test";
}

public sealed class CutoverScanGate : ILibraryPostScanTask
{
    private const string TestPath = "/config/cutover-test";
    private const string RegistryPath = "/config/plugins/Jellyfin.Plugin.RyokanCompanion/native-franchise/library-groups.json";

    public async Task Run(IProgress<double> progress, CancellationToken cancellationToken)
    {
        var arm = Path.Combine(TestPath, "arm");
        if (!File.Exists(arm) || !File.Exists(RegistryPath))
        {
            return;
        }

        using var registry = JsonDocument.Parse(File.ReadAllText(RegistryPath));
        if (registry.RootElement.GetProperty("revision").GetGuid() != Guid.Parse(File.ReadAllText(arm)))
        {
            return;
        }

        File.Move(arm, Path.Combine(TestPath, "entered"));
        try
        {
            while (!File.Exists(Path.Combine(TestPath, "release")))
            {
                await Task.Delay(100, cancellationToken).ConfigureAwait(false);
            }
        }
        finally
        {
            File.WriteAllText(Path.Combine(TestPath, "finished"), cancellationToken.IsCancellationRequested ? "cancelled" : "released");
        }
    }
}
