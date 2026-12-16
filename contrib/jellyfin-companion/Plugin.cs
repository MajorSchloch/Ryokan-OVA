using MediaBrowser.Common.Configuration;
using MediaBrowser.Common.Plugins;
using MediaBrowser.Controller;
using MediaBrowser.Controller.Plugins;
using MediaBrowser.Model.Plugins;
using MediaBrowser.Model.Serialization;
using Microsoft.AspNetCore.Hosting;
using Microsoft.Extensions.DependencyInjection;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed class CompanionConfiguration : BasePluginConfiguration
{
    public string LibraryName { get; set; } = "Anime";
    public string[] PreviewFranchiseIds { get; set; } = [];
    public bool EnableAutomaticUpdates { get; set; } = true;
    public string[] AutomaticFranchiseIds { get; set; } = [];
    public string[] NativeWatchOrderFranchiseIds { get; set; } = [];
}

public sealed class Plugin : BasePlugin<CompanionConfiguration>, IHasWebPages
{
    public Plugin(IApplicationPaths paths, IXmlSerializer serializer) : base(paths, serializer)
    {
        PosterCache = Path.Combine(paths.CachePath, "ryokan-season-posters");
        Instance = this;
    }

    internal string PosterCache { get; }

    internal static Plugin Instance { get; private set; } = null!;
    public override Guid Id => Guid.Parse("948884d3-3465-4b15-9b4a-3731b4d95cec");
    public override string Name => "Ryokan Companion";
    public override string Description => "Show native grouped anime series and watch guides in Jellyfin.";
    public IEnumerable<PluginPageInfo> GetPages() =>
        [new() { Name = "RyokanCompanion", DisplayName = Name, EmbeddedResourcePath = "Jellyfin.Plugin.RyokanCompanion.Web.settings.html" }];
}

public sealed class ServiceRegistrator : IPluginServiceRegistrator
{
    public void RegisterServices(IServiceCollection services, IServerApplicationHost applicationHost)
    {
        services.AddSingleton<FranchiseLibrary>();
        services.AddSingleton<SeasonPosters>();
        services.AddSingleton<NativeLayoutState>();
        NativeNextUp.Register(services);
        services.Configure<Microsoft.AspNetCore.Mvc.MvcOptions>(options => options.Conventions.Add(new SeasonDisplayConvention()));
        services.AddSingleton<NativeFranchiseMigration>();
        services.AddHostedService<AutomaticFranchiseUpdates>();
        services.AddSingleton<IStartupFilter, WebLoader>();
    }
}
