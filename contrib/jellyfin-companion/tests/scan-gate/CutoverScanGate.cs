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
    private const string NativePath = "/config/plugins/Jellyfin.Plugin.RyokanCompanion/native-franchise";

    public async Task Run(IProgress<double> progress, CancellationToken cancellationToken)
    {
        var arm = Path.Combine(TestPath, "arm");
        var registryPath = Path.Combine(NativePath, "library-groups.json");
        if (!File.Exists(registryPath))
        {
            return;
        }

        using var registry = JsonDocument.Parse(File.ReadAllText(registryPath));
        if (File.Exists(Path.Combine(TestPath, "trace-enabled")))
        {
            File.AppendAllText(Path.Combine(TestPath, "trace"), JsonSerializer.Serialize(registry.RootElement) + "\n");
        }
        if (!File.Exists(arm))
        {
            return;
        }
        var target = Guid.Parse(File.ReadAllText(arm));
        var revision = registry.RootElement.GetProperty("revision").GetGuid();
        var applying = Path.Combine(NativePath, "preview/applying");
        var reached = File.Exists(Path.Combine(TestPath, "before-publish"))
            ? revision != target && File.Exists(applying) && Guid.Parse(File.ReadAllText(applying)) == target
            : revision == target;
        if (!reached)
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
