using System.Text.Json;
using MediaBrowser.Common.Configuration;
using MediaBrowser.Common.Plugins;
using MediaBrowser.Controller.Library;
using MediaBrowser.Model.Plugins;
using MediaBrowser.Model.Serialization;

namespace RyokanCompanion.Testing;

public sealed class ScanGatePlugin(IApplicationPaths paths, IXmlSerializer serializer)
    : BasePlugin<BasePluginConfiguration>(paths, serializer)
{
    public override Guid Id => new("4d37e282-6d43-45ae-ad3d-c4ce8e40eb8f");
    public override string Name => "Ryokan cutover test";
    public override string Description => "Disposable library scan barrier.";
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
        var target = File.ReadAllText(arm);
        var revision = registry.RootElement.GetProperty("revision").GetGuid();
        var applying = Path.Combine(NativePath, "preview/applying");
        var applyingId = File.Exists(applying) ? Guid.Parse(File.ReadAllText(applying)) : (Guid?)null;
        var reached = target switch
        {
            "automatic-staging" => applyingId.HasValue && applyingId != revision,
            "automatic-cutover" => applyingId == revision && File.Exists(Path.Combine(NativePath, "preview/rollback.json")),
            _ when File.Exists(Path.Combine(TestPath, "before-publish")) =>
                applyingId == Guid.Parse(target) && revision != applyingId,
            _ => revision == Guid.Parse(target)
        };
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
