using System.Text.Json;
using System.Xml;
using MediaBrowser.Controller.Entities.TV;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed record ReplacementRequest(string Alias, int SourceProviderId, int Episode, string Previous,
    string Staged, long PreviousBytes, long StagedBytes, string Nonce);

public sealed partial class NativeFranchiseMigration
{
    private static bool ValidReplacement(ReplacementRequest request)
    {
        const string suffix = ".ryokan-new";
        if (request.Nonce is not { Length: 32 } || !request.Nonce.All(char.IsAsciiHexDigitLower)
            || request.SourceProviderId == 0 || request.Episode < 1 || request.PreviousBytes < 1 || request.StagedBytes < 1
            || !FranchiseGuide.IsPlainName(request.Alias) || request.Alias.StartsWith('.')
            || !RelativeVideo(request.Previous) || Path.GetDirectoryName(request.Previous) != "Season 01"
            || request.Staged is not { Length: > 0 and <= 2048 })
            return false;
        var file = Path.GetFileName(request.Staged);
        if (request.Staged != "Season 01/" + file || !file.StartsWith('.')
            || !file.EndsWith(suffix, StringComparison.Ordinal) || file.Length <= 1 + suffix.Length)
            return false;
        var name = file[1..^suffix.Length];
        return FranchiseGuide.IsPlainName(name) && !name.StartsWith('.')
            && Path.GetExtension(name).ToLowerInvariant() is ".mkv" or ".mp4" or ".avi" or ".wmv" or ".webm" or ".m4v" or ".ts";
    }

    // Readiness is a point-in-time check. Ryokan owns the staged file and
    // atomically replaces the registered source. No link or user data changes.
    internal string? CheckReplacement(ReplacementRequest request)
    {
        if (!ValidReplacement(request) || !operation.Wait(0)) return null;
        try
        {
            EnsureNoWatchOrderChange();
            if (File.Exists(NativeLibraryPlan.PlanPath) || File.Exists(NativeLibraryPlan.ApplyingPath)
                || File.Exists(NativeLibraryPlan.RollbackPath)) return null;

            var registry = state.Registry();
            bool AliasMatches(string? alias) => string.Equals(alias, request.Alias, StringComparison.OrdinalIgnoreCase);
            bool Claims(GuideRelease release) => AliasMatches(release.Alias) || release.SourceProviderId == request.SourceProviderId;
            var owners = registry.Groups.Where(g => g.Guide?.Releases.Any(Claims) == true
                || g.Layout.Seasons.Any(s => AliasMatches(Path.GetFileName(s.SourceFolder))
                    || s.AniListId == request.SourceProviderId || s.Videos.Any(v => v.SpecialAniListId == request.SourceProviderId))).ToArray();
            if (owners.Length == 0) return "unmanaged";

            var config = Plugin.Instance.Configuration;
            if (owners is not [var owner] || owner.Guide is not { } guide
                || !config.EnableAutomaticUpdates || config.PreviewFranchiseIds.Length != 0
                || !InScope(guide, config.AutomaticFranchiseIds.ToHashSet(StringComparer.Ordinal))
                || guide.Releases.Where(Claims).ToArray() is not [var release]
                || release.Alias != request.Alias || release.SourceProviderId != request.SourceProviderId
                || guide.FranchiseId != owner.Layout.FranchiseId || CatalogRoot() is not { } root) return null;

            var layout = owner.Layout;
            if (!Cursors().TryGetValue(layout.SeriesPath, out var cursor) || cursor.Inventory != Inventory(layout)) return null;
            var catalog = FranchiseCatalog.Read(Path.Combine(root, FranchiseCatalog.FileName), registry);
            var claims = catalog.Franchises.SelectMany(g => g.Releases.Where(Claims).Select(r => (Guide: g, Release: r))).ToArray();
            if (claims is not [var claim] || claim.Guide.FranchiseId != guide.FranchiseId
                || claim.Release.AniListId != release.AniListId || claim.Release.Alias != release.Alias
                || claim.Release.SourceProviderId != release.SourceProviderId
                || catalog.RetirementRevision is not long revision || revision < cursor.Revision
                || (catalog.Retirements ?? []).Any(r => r.Id > cursor.Revision
                    && (AliasMatches(r.Alias) || r.SourceProviderId == request.SourceProviderId))) return null;

            var folder = Path.Combine(root, release.Alias);
            var seasons = layout.Seasons.Where(s => s.AniListId == release.AniListId
                || AliasMatches(Path.GetFileName(s.SourceFolder))).ToArray();
            return seasons.All(s => s.SourceFolder == folder && s.AniListId == release.AniListId)
                && ReadySlot(layout, seasons, cursor, request) ? "ready" : null;
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException or InvalidOperationException
            or InvalidDataException or ArgumentException or JsonException or XmlException)
        {
            log.LogDebug(error, "Could not confirm the registered replacement slot.");
            return null;
        }
        finally
        {
            operation.Release();
        }
    }

    private bool ReadySlot(NativeLayout layout, NativeSeason[] seasons, SourceCursor cursor, ReplacementRequest request)
    {
        if (seasons.Where(s => !s.IsSpecials).ToArray() is not [var season]
            || season.Videos.Where(v => v.Number <= request.Episode && request.Episode <= (v.End ?? v.Number)).ToArray() is not [var video]
            || video.Number != request.Episode
            || video.SourcePath != Path.Combine(season.SourceFolder, request.Previous)
            || !CompleteRelease(season.SourceFolder, seasons)
            || !ConfirmedEpisode(layout, season, video, cursor, request.SourceProviderId)) return false;

        var staged = Path.Combine(season.SourceFolder, request.Staged);
        if (!Readable(video.SourcePath, request.PreviousBytes) || !Readable(staged, request.StagedBytes)) return false;
        // Do not acknowledge the handoff until any remembered selections
        // are durable. Ryokan can safely retry while it still has both files.
        return RememberTracks(layout, season, video, cursor, request.SourceProviderId, staged)
            && !PlayingSeries(layout);
    }

    private bool ConfirmedEpisode(NativeLayout layout, NativeSeason season, NativeVideo video, SourceCursor cursor, int provider)
    {
        var target = SeasonFolder(season);
        try
        {
            return !season.IsSpecials && !video.SpecialAniListId.HasValue && cursor.Episodes.TryGetValue(video.TargetPath, out var id)
                && Path.GetFullPath(video.TargetPath) == video.TargetPath
                && Path.GetDirectoryName(layout.SeriesPath) == NativeLayoutState.LibraryPath
                && Path.GetDirectoryName(target) == layout.SeriesPath && Path.GetDirectoryName(video.TargetPath) == target
                && new DirectoryInfo(NativeLayoutState.LibraryPath).LinkTarget is null
                && new DirectoryInfo(layout.SeriesPath).LinkTarget is null && new DirectoryInfo(target).LinkTarget is null
                && CanProtect(season, video, video.SourcePath, provider, id)
                && library.GetItemById(id) is Episode episode && library.GetItemById(episode.SeriesId) is Series series
                && Path.TrimEndingDirectorySeparator(series.Path) == layout.SeriesPath && !PlayingSeries(layout);
        }
        catch (XmlException)
        {
            return false;
        }
    }

    private static bool CompleteRelease(string folder, NativeSeason[] seasons)
    {
        // The release alias itself may be a Ryokan-managed directory link.
        // Never follow another link into an unrelated directory or media file.
        foreach (var entry in new DirectoryInfo(folder).EnumerateFileSystemInfos("*", SearchOption.AllDirectories))
            if (entry.LinkTarget is not null) return false;
        return NativeViewBuilder.StillCoversSource(folder, seasons);
    }

    private static bool Readable(string path, long expected)
    {
        var file = new FileInfo(path);
        if (!file.Exists || file.LinkTarget is not null || file.Length != expected
            || (file.Attributes & (FileAttributes.Directory | FileAttributes.Device | FileAttributes.ReparsePoint)) != 0)
            return false;
        using var stream = file.OpenRead();
        return stream.CanSeek && stream.Length == expected && stream.ReadByte() >= 0;
    }
}
