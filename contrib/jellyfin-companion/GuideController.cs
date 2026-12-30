using System.Text.Json;
using Jellyfin.Data;
using Jellyfin.Database.Implementations.Enums;
using MediaBrowser.Controller.Library;
using MediaBrowser.Controller.Net;
using MediaBrowser.Controller.Session;
using MediaBrowser.Model.Session;
using Microsoft.AspNetCore.Authorization;
using Microsoft.AspNetCore.Mvc;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

[ApiController, Route("RyokanCompanion")]
[ResponseCache(NoStore = true, Location = ResponseCacheLocation.None)]
public sealed class GuideController(
    IAuthorizationContext auth, IUserManager users, FranchiseLibrary library, ISessionManager sessions, ILogger<GuideController> log) : ControllerBase
{
    private static readonly JsonSerializerOptions GuideJson = new(JsonSerializerDefaults.Web);

    [Authorize, HttpGet("Health")]
    public async Task<IActionResult> Health([FromServices] NativeFranchiseMigration migration)
    {
        var identity = await auth.GetAuthorizationInfo(HttpContext).ConfigureAwait(false);
        if (!identity.IsAuthenticated || identity.IsApiKey || identity.UserId == Guid.Empty) return Unauthorized();
        var user = users.GetUserById(identity.UserId);
        if (user is null || user.HasPermission(PermissionKind.IsDisabled)
            || !user.HasPermission(PermissionKind.IsAdministrator)) return Forbid();
        return new JsonResult(migration.Health.Read(Plugin.Instance.Configuration), GuideJson);
    }

    // Separate from the administrator dashboard. Only the server integration
    // can exchange these constrained cases, never a Jellyfin viewer session.
    [Authorize, HttpGet("Decisions")]
    public async Task<IActionResult> Decisions([FromServices] NativeFranchiseMigration migration)
    {
        var identity = await auth.GetAuthorizationInfo(HttpContext).ConfigureAwait(false);
        if (!identity.IsAuthenticated || !identity.IsApiKey) return Forbid();
        return new JsonResult(migration.Health.Decisions(Plugin.Instance.Configuration), GuideJson);
    }

    [Authorize, HttpPost("Decisions/{id}/{choice}")]
    public async Task<IActionResult> Decide(string id, string choice, [FromServices] NativeFranchiseMigration migration)
    {
        var identity = await auth.GetAuthorizationInfo(HttpContext).ConfigureAwait(false);
        if (!identity.IsAuthenticated || !identity.IsApiKey) return Forbid();
        return migration.Health.Submit(Plugin.Instance.Configuration, id, choice) ? NoContent() : Conflict();
    }

    [Authorize, HttpPost("Replacement")]
    public async Task<IActionResult> Replacement([FromBody] ReplacementRequest request,
        [FromServices] NativeFranchiseMigration migration)
    {
        var identity = await auth.GetAuthorizationInfo(HttpContext).ConfigureAwait(false);
        if (!identity.IsAuthenticated || !identity.IsApiKey) return Forbid();
        var status = migration.CheckReplacement(request);
        return status is null ? Conflict() : new JsonResult(new { request.Nonce, status }, GuideJson);
    }

    [Authorize, HttpGet("Counter/{itemId:guid}")]
    public Task<IActionResult> Counter(Guid itemId) => ReadDetails(itemId, overview: false);

    [Authorize, HttpGet("Overview/{itemId:guid}")]
    public Task<IActionResult> Overview(Guid itemId) => ReadDetails(itemId, overview: true);

    private async Task<IActionResult> ReadDetails(Guid itemId, bool overview)
    {
        var identity = await auth.GetAuthorizationInfo(HttpContext).ConfigureAwait(false);
        if (!identity.IsAuthenticated || identity.IsApiKey || identity.UserId == Guid.Empty) return Unauthorized();
        var user = users.GetUserById(identity.UserId);
        if (user is null || user.HasPermission(PermissionKind.IsDisabled)) return Forbid();
        var playback = user.HasPermission(PermissionKind.EnableMediaPlayback);
        if (!overview && !playback) return Forbid();
        try
        {
            object? result = overview ? library.GetOverview(itemId, user, playback) : library.GetCounter(itemId, user);
            return result is null ? NoContent() : new JsonResult(result, GuideJson);
        }
        catch (Exception error) when (error is IOException or InvalidDataException or UnauthorizedAccessException
            or JsonException or InvalidOperationException or ArgumentException)
        {
            log.LogDebug(error, "Unable to verify episode availability");
            return NoContent();
        }
    }

    [Authorize, HttpGet("Guide/{itemId:guid}")]
    public Task<IActionResult> Guide(Guid itemId) => OpenGuide(itemId, play: false);

    [Authorize, HttpPost("Guide/{itemId:guid}/Play")]
    public Task<IActionResult> Play(Guid itemId) => OpenGuide(itemId, play: true);

    private async Task<IActionResult> OpenGuide(Guid itemId, bool play)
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
            var allowed = user.HasPermission(PermissionKind.EnableMediaPlayback);
            var guide = library.GetGuide(itemId, user, showOrder: !play && allowed);
            if (guide is null) return NotFound();
            if (!play) return new JsonResult(guide, GuideJson);
            if (!allowed) return Forbid();
            if (guide.Playback.Next is not { ItemId: not null } next || guide.Playback.Queue.Length == 0) return Conflict();

            var session = await sessions.GetSessionByAuthenticationToken(identity.Token, identity.DeviceId,
                HttpContext.Connection.RemoteIpAddress?.ToString() ?? string.Empty).ConfigureAwait(false);
            if (session.UserId != user.Id || !session.SupportsRemoteControl || session.NowPlayingItem is not null)
                return Conflict();
            await sessions.SendPlayCommand(session.Id, session.Id, new PlayRequest
            {
                ItemIds = guide.Playback.Queue,
                StartPositionTicks = next.PositionTicks,
                PlayCommand = PlayCommand.PlayNow,
                ControllingUserId = user.Id
            }, HttpContext.RequestAborted).ConfigureAwait(false);
            return NoContent();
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
