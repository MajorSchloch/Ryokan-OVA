using System.Text.Json;
using Jellyfin.Data;
using Jellyfin.Database.Implementations.Enums;
using MediaBrowser.Controller.Library;
using MediaBrowser.Controller.Net;
using Microsoft.AspNetCore.Authorization;
using Microsoft.AspNetCore.Mvc;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

[ApiController, Route("RyokanCompanion")]
[ResponseCache(NoStore = true, Location = ResponseCacheLocation.None)]
public sealed class GuideController(
    IAuthorizationContext auth, IUserManager users, FranchiseLibrary library, ILogger<GuideController> log) : ControllerBase
{
    private static readonly JsonSerializerOptions GuideJson = new(JsonSerializerDefaults.Web);

    [Authorize, HttpGet("Guide/{collectionId:guid}")]
    public async Task<IActionResult> Guide(Guid collectionId)
    {
        var identity = await auth.GetAuthorizationInfo(HttpContext).ConfigureAwait(false);
        if (!identity.IsAuthenticated || identity.IsApiKey || identity.UserId == Guid.Empty)
        {
            return Unauthorized();
        }

        var user = users.GetUserById(identity.UserId);
        if (user is null || user.HasPermission(PermissionKind.IsDisabled))
        {
            return Unauthorized();
        }

        try
        {
            var guide = library.GetGuide(collectionId, user);
            return guide is null ? NotFound() : new JsonResult(guide, GuideJson);
        }
        catch (Exception error) when (error is IOException or InvalidDataException or JsonException or InvalidOperationException)
        {
            log.LogWarning(error, "The Ryokan franchise guide is unavailable");
            return StatusCode(503);
        }
    }

    [AllowAnonymous, HttpGet("guide.js")]
    public IActionResult Script() => File(Resource("guide.js"), "application/javascript; charset=utf-8");

    [AllowAnonymous, HttpGet("guide.css")]
    public IActionResult Styles() => File(Resource("guide.css"), "text/css; charset=utf-8");

    private static Stream Resource(string name) =>
        typeof(GuideController).Assembly.GetManifestResourceStream($"Jellyfin.Plugin.RyokanCompanion.Web.{name}")!;
}
