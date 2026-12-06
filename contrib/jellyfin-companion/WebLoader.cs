using System.Text;
using System.Text.Encodings.Web;
using MediaBrowser.Common.Net;

using MediaBrowser.Controller.Configuration;
using Microsoft.AspNetCore.Builder;
using Microsoft.AspNetCore.Hosting;
using Microsoft.AspNetCore.Http;
using Microsoft.AspNetCore.Http.Features;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed class WebLoader(IServerConfigurationManager configuration) : IStartupFilter
{
    public Action<IApplicationBuilder> Configure(Action<IApplicationBuilder> next) => app =>
    {
        var prefix = configuration.GetNetworkConfiguration().BaseUrl.TrimEnd('/');
        app.Use((HttpContext context, Func<Task> following) => AddGuideAssets(context, following, prefix));
        next(app);
    };

    private static async Task AddGuideAssets(HttpContext context, Func<Task> next, string prefix)
    {
        var request = context.Request;
        if ((request.Path != prefix + "/web/" && request.Path != prefix + "/web/index.html")
            || (!HttpMethods.IsGet(request.Method) && !HttpMethods.IsHead(request.Method)))
        {
            await next().ConfigureAwait(false);
            return;
        }

        var headers = new[] { "Accept-Encoding", "If-None-Match", "If-Modified-Since", "Range", "If-Range" };
        var originalHeaders = headers.ToDictionary(name => name, name => request.Headers[name]);
        foreach (var name in headers)
        {
            request.Headers.Remove(name);
        }

        var original = context.Response.Body;
        await using var buffer = new EntryDocumentBuffer(original);
        var prior = context.Features.Get<IHttpResponseBodyFeature>()!;
        var feature = new EntryDocumentBodyFeature(buffer, prior);
        context.Features.Set<IHttpResponseBodyFeature>(feature);
        try
        {
            await next().ConfigureAwait(false);
            context.Features.Set(prior);
            if (buffer.Passthrough)
            {
                return;
            }

            var response = context.Response;
            ReadOnlyMemory<byte> document = buffer.Captured;
            if (response.StatusCode == 200 && !response.HasStarted
                && response.ContentType?.StartsWith("text/html", StringComparison.OrdinalIgnoreCase) == true
                && !response.Headers.ContainsKey("Content-Encoding"))
            {
                response.Headers.CacheControl = "no-store";
                response.Headers.Remove("ETag");
                response.Headers.Remove("Last-Modified");
                response.Headers.Remove("Accept-Ranges");
                if (HttpMethods.IsHead(request.Method))
                {
                    response.ContentLength = null;
                    return;
                }

                var html = Encoding.UTF8.GetString(document.Span);
                var end = html.IndexOf("</head>", StringComparison.OrdinalIgnoreCase);
                if (end >= 0 && !html.Contains("id=\"ryokan-companion-web\"", StringComparison.Ordinal))
                {
                    var root = HtmlEncoder.Default.Encode(prefix + "/RyokanCompanion");
                    var assets = $"<link rel=\"stylesheet\" href=\"{root}/guide.css\"><script id=\"ryokan-companion-web\" defer src=\"{root}/guide.js\"></script>";
                    document = Encoding.UTF8.GetBytes(html.Insert(end, assets));
                    response.ContentLength = document.Length;
                }
            }

            await original.WriteAsync(document, context.RequestAborted).ConfigureAwait(false);
        }
        finally
        {
            context.Features.Set(prior);
            foreach (var (name, value) in originalHeaders)
            {
                if (value.Count == 0) request.Headers.Remove(name);
                else request.Headers[name] = value;
            }
        }
    }
}
