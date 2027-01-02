using System.Security.Cryptography;
using System.Text.Json;
using Jellyfin.Data.Enums;
using MediaBrowser.Controller.Entities;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Model.Tasks;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

// The old registration is the authority for every path we may move. A catalog
// receipt only proves why an already registered source went away.
internal sealed record SourceCursor(long Revision, string Inventory, Dictionary<string, Guid> Episodes,
    Dictionary<int, int>? RetiredSlots = null, Dictionary<Guid, Dictionary<Guid, string>>? Departed = null);
internal sealed record TargetChange(string PreviousPath, Guid PreviousId, long Receipt);
internal sealed record SourceChange(Guid Id, Guid PreviousRevision, NativeRegistration Before,
    NativeRegistration After, string Root, long Revision, string[] Retire, Dictionary<string, string> Install,
    Dictionary<string, Guid> Stable, Dictionary<string, string[]> PendingImports,
    Dictionary<string, TargetChange>? ChangedTargets = null);

public sealed partial class NativeFranchiseMigration
{
    private readonly Dictionary<string, (long Revision, DateTime Until, string Reason)> maintenanceRetries = new(StringComparer.Ordinal);
    private static string MaintenanceJournal => Path.Combine(NativeLayoutState.Folder, "maintenance-pending.json");
    private static string CursorPath => Path.Combine(NativeLayoutState.Folder, "maintenance-cursors.json");
    private static string Archive(Guid id) => Path.Combine(NativeLayoutState.Folder, "maintenance-history", id.ToString("N"));
    private bool ScanRunning() => tasks.ScheduledTasks.Any(t => t.ScheduledTask.Key == "RefreshLibrary" && t.State != TaskState.Idle);
    private string Inventory(NativeLayout layout) =>
        Convert.ToHexString(SHA256.HashData(JsonSerializer.SerializeToUtf8Bytes(
            new { layout, features = state.Find(layout.SeriesPath)?.Features }, FranchiseGuide.JsonOptions)));

    // A Jellyfin scan can de-index a broken symlink before our scan-completed
    // notification. Remember its last verified native ID, never its title.
    private SourceCursor Baseline(NativeLayout layout, long revision)
    {
        var items = VerifyNative(layout);
        return new SourceCursor(revision, Inventory(layout), layout.Seasons.SelectMany(s => s.Videos)
            .ToDictionary(v => v.TargetPath, v => items[v.TargetPath].Id, StringComparer.Ordinal));
    }

    // Another scan may start before the next timer tick. Capture the verified
    // IDs as part of activation so the just-added episodes are covered too.
    private void RememberActivated(NativeLibraryPlan plan, IEnumerable<FranchiseChange> changes)
    {
        if (!plan.Automatic) return;
        try
        {
            var catalog = FranchiseCatalog.Read(Path.Combine(plan.SourceRoot, FranchiseCatalog.FileName), state.Registry());
            if (catalog.RetirementRevision is not long revision || revision < 0) return;
            var cursors = Cursors();
            foreach (var change in changes)
            {
                var layout = change.Next.Layout;
                var cursor = cursors.GetValueOrDefault(layout.SeriesPath);
                if (cursor?.Revision > revision || layout.Seasons.GroupBy(s => s.SourceFolder)
                    .Any(g => !NativeViewBuilder.StillCoversSource(g.Key, g))) continue;
                cursors[layout.SeriesPath] = Baseline(layout, revision) with { RetiredSlots = cursor?.RetiredSlots, Departed = cursor?.Departed };
            }
            WriteCursors(cursors);
        }
        catch (Exception error) when (error is InvalidOperationException or IOException or UnauthorizedAccessException or JsonException)
        {
            log.LogWarning("Will retry source verification after activation: {Reason}", error.Message);
        }
    }

    private const int CursorLimit = 32 * 1024 * 1024;
    private static Dictionary<string, SourceCursor> Cursors() => File.Exists(CursorPath)
        ? FranchiseGuide.ReadJson<Dictionary<string, SourceCursor>>(CursorPath, CursorLimit) : [];

    private static void WriteCursors(Dictionary<string, SourceCursor> cursors, string? stage = null)
    {
        // Historical fingerprints are optional. If they grow too large, a
        // returning format may need review, but active IDs must remain readable.
        if (JsonSerializer.SerializeToUtf8Bytes(cursors, FranchiseGuide.JsonOptions).Length > CursorLimit)
        {
            cursors = cursors.ToDictionary(p => p.Key, p => p.Value with { Departed = null });
            if (JsonSerializer.SerializeToUtf8Bytes(cursors, FranchiseGuide.JsonOptions).Length > CursorLimit)
                throw new IOException("The registered playback inventory exceeds the supported size.");
        }
        NativeLayoutState.WriteJson(stage ?? CursorPath, cursors);
    }

    // Jellyfin ties user data to the item path. A different release must never
    // reuse a retired slot, even if the whole franchise left and later returned.
    internal static Dictionary<int, int> RetiredSlots(string path) => Cursors().GetValueOrDefault(path)?.RetiredSlots ?? [];

    private static bool InScope(FranchiseGuide guide, HashSet<string> scope) =>
        scope.Count == 0 || scope.Contains(guide.FranchiseId)
        || (guide.ParentFranchiseId is { } parent && scope.Contains(parent));

    private static bool ValidReceipt(Retirement receipt, long revision) =>
        receipt.Id > 0 && receipt.Id <= revision && receipt.SourceProviderId != 0
        && FranchiseGuide.IsPlainName(receipt.Alias) && receipt.Paths is { Length: > 0 }
        && receipt.Paths.All(RelativeVideo) && receipt.Paths.Distinct(StringComparer.Ordinal).Count() == receipt.Paths.Length
        && (receipt.Replacement is null || (!receipt.WholeRelease && receipt.Paths.Length == 1
            && RelativeVideo(receipt.Replacement) && receipt.Replacement != receipt.Paths[0]));

    private static bool RelativeVideo(string? path) => path is { Length: > 0 and <= 2048 }
        && !Path.IsPathRooted(path) && path.Split('/').All(p => FranchiseGuide.IsPlainName(p) && !p.StartsWith('.'));

    // Establish a baseline only while the whole registration is present.
    // Replayed events, downgraded catalogs and first contact during an outage
    // must never grant permission to retire a link.
    private sealed class AwaitingReplacementIndex(string path) : InvalidOperationException
    {
        internal string Path { get; } = path;
    }

    private async Task<bool> MaintainSources(FranchiseCatalog catalog, string root, HashSet<string> scope,
        Lazy<ILookup<string, Series>> indexed, Dictionary<string, SourceCursor> cursors, List<string> held, Dictionary<string, string> needsScan,
        SyncPass pass, CancellationToken token)
    {
        if (catalog.RetirementRevision is not long revision || revision < 0) return false;
        var events = catalog.Retirements ?? [];
        var changed = false;
        var registry = state.Registry();
        var receipts = Receipts(events, revision);
        foreach (var group in registry.Groups)
        {
            token.ThrowIfCancellationRequested();
            var layout = group.Layout;
            if (group.Guide is not { } guide || !InScope(guide, scope)) continue;
            try
            {
                var cursor = cursors.GetValueOrDefault(layout.SeriesPath);
                if (maintenanceRetries.TryGetValue(layout.SeriesPath, out var retry))
                {
                    if (retry.Revision == revision && DateTime.UtcNow < retry.Until)
                        throw new InvalidOperationException(retry.Reason);
                    maintenanceRetries.Remove(layout.SeriesPath);
                }
                if (cursor?.Revision > revision)
                    throw new MappingConflict("The retirement history went backwards. Verify the Ryokan database.");
                var inventory = Inventory(layout);
                var listed = catalog.Franchises.Any(g => g.FranchiseId == guide.FranchiseId);
                if (cursor?.Revision == revision && cursor.Inventory == inventory && listed) continue;
                if (layout.Seasons.GroupBy(s => s.SourceFolder).All(g => NativeViewBuilder.StillCoversSource(g.Key, g)))
                {
                    if (cursor?.Revision == revision && cursor.Inventory == inventory) continue;
                    cursors[layout.SeriesPath] = cursor?.Inventory == inventory
                        ? cursor with { Revision = revision } : Baseline(layout, revision) with { RetiredSlots = cursor?.RetiredSlots, Departed = cursor?.Departed };
                    changed = true;
                    continue;
                }
                if (cursor is null || cursor.Inventory != inventory)
                {
                    if (!listed) throw new InvalidOperationException("The registered source and guide are unavailable. Check the mount.");
                    continue;
                }
                var relevant = RelevantReceipts(layout, receipts, cursor);
                if (relevant.Length == 0)
                {
                    if (!listed) throw new InvalidOperationException("Missing source and guide without a matching Ryokan removal. Check the mount.");
                    continue;
                }
                if (PlayingSeries(layout))
                {
                    // Its old links are expected to be missing until playback stops.
                    pass.DeferredMaintenance.Add(guide.FranchiseId);
                    pass.DeferPlayback(guide, "Source file changes");
                    continue;
                }
                var change = PlanMaintenance(group, catalog, root, indexed.Value, relevant, revision, cursor);
                if (change is null) continue;
                var playback = PlanPlayback(change, cursor, pass);
                if (playback is null)
                {
                    pass.DeferredMaintenance.Add(guide.FranchiseId);
                    pass.Report(guide, SyncProblem.Progress);
                    held.Add($"{guide.Title} ({guide.FranchiseId}): Choose the conflicting playback history in Ryokan Review.");
                    continue;
                }
                if (changed) WriteCursors(cursors);
                await CommitMaintenance(change, catalog, playback, token).ConfigureAwait(false);
                var replacements = change.After.Layout.Seasons.SelectMany(s => s.Videos)
                    .Count(v => change.Install.ContainsKey(v.TargetPath));
                var removed = layout.Seasons.Sum(s => s.Videos.Length) - change.Stable.Count;
                pass.Change = new(group.CorrectedTitle ?? layout.Title, replacements, removed, DateTimeOffset.UtcNow);
                pass.Record(guide, SyncAction.Replaced, replacements);
                pass.Record(guide, SyncAction.Removed, removed);
                return true; // Re-read the catalog, index and scope after our scan.
            }
            catch (AwaitingReplacementIndex waiting)
            {
                // A verified receipt can arrive before Jellyfin indexes its file.
                // Share the ordinary scan budget, even across repeated retries.
                var inventory = $"replacement:{waiting.Path}";
                if (IndexDue(guide.FranchiseId, inventory))
                    needsScan[guide.FranchiseId] = inventory;
                pass.DeferredMaintenance.Add(guide.FranchiseId);
                pass.Report(guide, SyncProblem.Indexing);
            }
            catch (Exception error) when (error is InvalidOperationException or IOException or UnauthorizedAccessException)
            {
                pass.Report(guide, error is MappingConflict conflict ? conflict.Problem
                    : error is IOException or UnauthorizedAccessException ? SyncProblem.Storage : SyncProblem.Source);
                held.Add($"{guide.Title} ({guide.FranchiseId}): {error.Message}");
                if (File.Exists(MaintenanceJournal)) return true;
            }
        }
        if (changed) WriteCursors(cursors);
        return false;
    }

    private static ILookup<string, Retirement> Receipts(Retirement[] events, long revision) =>
        events.Where(r => r is not null).GroupBy(r => r.Id)
            .Where(g => g.Count() == 1 && ValidReceipt(g.First(), revision))
            .Select(g => g.First()).ToLookup(r => r.Alias, StringComparer.Ordinal);

    private static Retirement[] RelevantReceipts(NativeLayout layout, ILookup<string, Retirement> receipts, SourceCursor cursor) =>
        layout.Seasons.Select(s => Path.GetFileName(s.SourceFolder)).Distinct()
            .SelectMany(alias => receipts[alias]).Where(r => r.Id > cursor.Revision).ToArray();

    // A null index is the early, links-only pass. It cannot authorize removals,
    // slot changes, new imports, or a commit to the registered library.
    private SourceChange? PlanMaintenance(NativeRegistration before, FranchiseCatalog catalog, string root,
        ILookup<string, Series>? indexed, Retirement[] receipts, long revision, SourceCursor cursor)
    {
        var layout = before.Layout;
        var guide = before.Guide!;
        var published = catalog.Franchises.SingleOrDefault(g => g.FranchiseId == guide.FranchiseId);
        var next = new List<NativeSeason>();
        var retire = new HashSet<string>(StringComparer.Ordinal);
        var install = new Dictionary<string, string>(StringComparer.Ordinal);
        var targets = new Dictionary<string, TargetChange>(StringComparer.Ordinal);
        var native = indexed is null ? null : FindGroup(layout);
        var current = native is null ? [] : RegularEpisodes(native);
        foreach (var release in layout.Seasons.GroupBy(s => s.SourceFolder))
        {
            var folder = release.Key;
            var alias = Path.GetFileName(folder);
            var prior = guide.Releases.Single(r => r.AniListId == release.First().AniListId);
            if (prior.Alias != alias || prior.SourceProviderId is null || Path.Combine(root, alias) != folder
                || release.Any(s => s.AniListId != prior.AniListId))
                throw new MappingConflict("The registered source identity changed.");
            var saved = release.SelectMany(s => s.Videos).ToArray();
            var files = Directory.Exists(folder) ? NativeViewBuilder.SourceVideos(folder) : [];
            if (files.Count == 0 && Exists(folder) && !Directory.Exists(folder))
                throw new IOException("The source mount is unavailable.");
            var missing = saved.Where(v => !files.Contains(v.SourcePath)).ToArray();
            var claims = catalog.Franchises.SelectMany(g => g.Releases.Where(r => r.Alias == alias
                || r.SourceProviderId == prior.SourceProviderId).Select(r => (Guide: g, Release: r))).ToArray();
            if (claims.Any(c => c.Guide != published || c.Release.Alias != alias || c.Release.AniListId != prior.AniListId
                || c.Release.SourceProviderId != prior.SourceProviderId) || claims.Length > 1)
                throw new MappingConflict("Another release may own this alias or provider ID.");
            if (missing.Length == 0)
            {
                next.AddRange(release);
                continue;
            }

            var evidence = receipts.Where(r => r.Alias == alias && r.SourceProviderId == prior.SourceProviderId).ToArray();
            var whole = evidence.Where(r => r.WholeRelease).ToArray();
            if (whole.Length > 0 && (whole.Length != 1 || claims.Length != 0 || Exists(folder)
                || !saved.Select(v => v.SourcePath).ToHashSet().SetEquals(whole[0].Paths.Select(p => Path.Combine(folder, p)))))
                throw new InvalidOperationException("The retired release does not match all registered videos.");
            if (whole.Length == 0 && claims.Length != 1)
                throw new InvalidOperationException("No current release owns the episode change.");
            foreach (var season in release)
            {
                var videos = new List<NativeVideo>();
                foreach (var video in season.Videos)
                {
                    if (files.Contains(video.SourcePath)) { videos.Add(video); continue; }
                    if (season.IsSpecials || video.SpecialAniListId.HasValue || (before.Features ?? []).Any(f => f.EpisodePath == video.TargetPath))
                        throw new MappingConflict("An attached special needs its own mapping check.", SyncProblem.Special);
                    var matches = receipts.Where(e => e.Alias == alias && e.Paths.Any(p => Path.Combine(folder, p) == video.SourcePath)).ToArray();
                    if (matches.Length != 1 || matches[0].SourceProviderId != prior.SourceProviderId || Exists(video.SourcePath))
                        throw new MappingConflict("A missing video needs one matching retirement receipt.");
                    var replacement = matches[0].Replacement;
                    if (indexed is null && replacement is null) return null;
                    if (replacement is not null)
                    {
                        var path = Path.Combine(folder, replacement);
                        if (receipts.Count(r => r.Alias == alias && r.Replacement == replacement) != 1
                            || saved.Any(v => v.SourcePath == path))
                            throw new MappingConflict("Multiple episodes claim the replacement video.");
                        if (!files.Contains(path) || !cursor.Episodes.ContainsKey(video.TargetPath)
                            || matches[0].ReplacementBytes != new FileInfo(path).Length)
                            throw new InvalidOperationException("The verified replacement file is unavailable or changed.");
                        var target = Path.ChangeExtension(video.TargetPath, Path.GetExtension(path));
                        if (indexed is null && (target != video.TargetPath || !CanProtect(season, video, path,
                                prior.SourceProviderId.Value, cursor.Episodes[video.TargetPath]))) return null;
                        var updated = indexed is null ? video with { SourcePath = path }
                            : VerifyReplacement(season, video, path, prior.SourceProviderId.Value, indexed);
                        if (target != video.TargetPath)
                        {
                            targets.Add(target, new(video.TargetPath, cursor.Episodes[video.TargetPath], matches[0].Id));
                            updated = updated with { TargetPath = target };
                        }
                        videos.Add(updated);
                        install.Add(updated.TargetPath, path);
                        foreach (var link in NativeViewBuilder.Companions(path, SeasonFolder(season), Path.GetFileNameWithoutExtension(video.TargetPath)))
                        {
                            if (new FileInfo(link.Source).LinkTarget is not null || !install.TryAdd(link.Target, link.Source))
                                throw new IOException("Ambiguous external track for the replacement.");
                        }
                    }
                    RetireVideo(video, replacement is null, retire, install);
                }
                if (videos.Count != 0)
                    next.Add(season with { Videos = videos.ToArray() });
                else
                {
                    var path = SeasonFolder(season);
                    retire.RemoveWhere(p => NativeViewBuilder.IsBelow(p, path));
                    retire.Add(path);
                }
            }
        }
        if (retire.Count == 0) return null;
        if (next.Count == 0)
        {
            retire.Clear();
            retire.Add(layout.SeriesPath);
        }
        var after = before with { Layout = layout with { Seasons = next.ToArray() }, Guide = published ?? guide };
        var pendingImports = indexed is null ? new Dictionary<string, string[]>() : PendingImports(before, after, indexed);
        if (indexed is not null) CheckNewInventory(before, after, pendingImports);
        var retained = next.SelectMany(s => s.Videos).Select(v => v.TargetPath).ToHashSet();
        var stable = cursor.Episodes.Where(p => retained.Contains(p.Key)).ToDictionary(p => p.Key, p => p.Value);
        foreach (var (target, old) in targets)
        {
            var id = library.GetNewItemId(target, typeof(Episode));
            if (id == Guid.Empty || cursor.Episodes.ContainsValue(id) || Exists(target)
                || (current.TryGetValue(old.PreviousPath, out var item) && item.Id != old.PreviousId))
                throw new MappingConflict("A replacement would reuse an active item or change an unexpected identity.");
            stable.Add(target, id);
        }
        if (stable.Count != retained.Count || stable.Values.Distinct().Count() != stable.Count
            || stable.Any(p => current.TryGetValue(p.Key, out var existing) && existing.Id != p.Value))
            throw new MappingConflict("The identity of a retained native episode changed.");
        return new SourceChange(Guid.NewGuid(), state.Registry().Revision, before, after, root, revision,
            retire.ToArray(), install, stable, pendingImports, targets);
    }

    private NativeVideo VerifyReplacement(NativeSeason season, NativeVideo video, string path, int provider,
        ILookup<string, Series> indexed)
    {
        var series = indexed[season.SourceFolder].SingleOrDefault();
        var episode = series is null ? null : RegularEpisodes(series).Values.SingleOrDefault(e => e.Path == path);
        if (episode is null) throw new AwaitingReplacementIndex(path);
        if (!NativeViewBuilder.HasProvider(series!, provider)
            || episode.ParentId != season.SourceSeasonId || episode.IndexNumber != video.Number
            || (episode.IndexNumberEnd ?? episode.IndexNumber) != (video.End ?? video.Number))
            throw new MappingConflict("Jellyfin must index the replacement under the same provider, season and episode range.");
        if (!CheckEpisodeEvidence(path, video, provider, indexed: true))
            throw new MappingConflict("The Ryokan episode metadata conflicts with the replacement.");
        return video with { SourceId = episode.Id, SourcePath = path };
    }

    private static void RetireVideo(NativeVideo video, bool deleting, HashSet<string> retire,
        Dictionary<string, string> install)
    {
        retire.Add(video.TargetPath);
        var stem = Path.GetFileNameWithoutExtension(video.TargetPath);
        var nfo = Path.ChangeExtension(video.TargetPath, ".nfo");
        if (deleting && Exists(nfo)) retire.Add(nfo);
        foreach (var file in Directory.EnumerateFiles(Path.GetDirectoryName(video.TargetPath)!))
        {
            var name = Path.GetFileName(file);
            if (!name.StartsWith(stem + ".", StringComparison.Ordinal)
                || !NativeViewBuilder.CompanionExtensions.Contains(Path.GetExtension(name))) continue;
            var actual = new FileInfo(file).LinkTarget;
            if (actual != Path.ChangeExtension(video.SourcePath, name[stem.Length..])
                && !(install.TryGetValue(file, out var replacement) && actual == replacement))
                throw new IOException("A companion track is no longer linked to the registered video.");
            retire.Add(file);
        }
    }

    // A replacement may land in the same scan as an import. Only leave extra
    // files for the normal append pass if they fill distinct, unoccupied slots.
    private Dictionary<string, string[]> PendingImports(NativeRegistration before, NativeRegistration after,
        ILookup<string, Series> indexed)
    {
        var pending = new Dictionary<string, string[]>(StringComparer.Ordinal);
        foreach (var group in after.Layout.Seasons.GroupBy(s => s.SourceFolder))
        {
            var files = NativeViewBuilder.SourceVideos(group.Key);
            var extras = files.Except(group.SelectMany(s => s.Videos).Select(v => v.SourcePath)).ToArray();
            if (extras.Length == 0) continue;
            var season = group.First();
            var provider = after.Guide!.Releases.Single(r => r.AniListId == season.AniListId).SourceProviderId;
            var original = indexed[group.Key].SingleOrDefault();
            if (group.Count() != 1 || season.IsSpecials || original is null || provider is not int id
                || !NativeViewBuilder.HasProvider(original, id))
                throw new InvalidOperationException("The concurrent import needs a unique indexed release.");
            var episodes = RegularEpisodes(original);
            var spans = before.Layout.Seasons.Where(s => s.SourceFolder == group.Key)
                .SelectMany(s => s.Videos).Select(v => (Start: v.Number, End: v.End ?? v.Number)).ToList();
            if (!files.SetEquals(episodes.Keys)) throw new IOException("Wait for the complete original release index.");
            foreach (var path in extras)
            {
                var item = episodes[path];
                if (item.ParentId != season.SourceSeasonId || item.IndexNumber is not int start || start <= 0
                    || (item.IndexNumberEnd ?? start) < start
                    || spans.Any(s => s.Start <= (item.IndexNumberEnd ?? start) && s.End >= start))
                    throw new MappingConflict("A concurrent import may overlap a registered episode.");
                spans.Add((start, item.IndexNumberEnd ?? start));
            }
            pending.Add(group.Key, extras);
        }
        return pending;
    }

    private static void CheckNewInventory(NativeRegistration before, NativeRegistration after,
        Dictionary<string, string[]> pendingImports)
    {
        foreach (var folder in before.Layout.Seasons.Select(s => s.SourceFolder).Distinct())
        {
            var seasons = after.Layout.Seasons.Where(s => s.SourceFolder == folder).ToArray();
            var expected = seasons.SelectMany(s => s.Videos).Select(v => v.SourcePath)
                .Concat(pendingImports.GetValueOrDefault(folder) ?? []).ToArray();
            var files = Directory.Exists(folder) ? NativeViewBuilder.SourceVideos(folder) : [];
            if (files.Count != expected.Length || !files.SetEquals(expected)
                || (files.Count == 0 && Exists(folder) && !Directory.Exists(folder)))
                throw new IOException("The source inventory changed. Wait for a complete scan.");
            foreach (var path in expected)
            {
                if (!NativeViewBuilder.IsBelow(path, folder) || new FileInfo(path).LinkTarget is not null)
                    throw new IOException("Unexpected source link or path.");
                for (var dir = new FileInfo(path).Directory; dir is not null && dir.FullName != folder; dir = dir.Parent)
                    if (dir.LinkTarget is not null) throw new IOException("Unexpected source directory link.");
                using var media = File.OpenRead(path);
                if (media.Length == 0) throw new IOException("A retained source is empty.");
            }
        }
        foreach (var season in after.Layout.Seasons)
        {
            var release = after.Guide!.Releases.SingleOrDefault(r => r.AniListId == season.AniListId);
            var prior = before.Guide!.Releases.Single(r => r.AniListId == season.AniListId);
            if (release is null || release.Alias != prior.Alias || release.SourceProviderId != prior.SourceProviderId)
                throw new MappingConflict("The remaining release changed its provider or folder.");
        }
    }

    private static string ArchivedPath(SourceChange change, string live) =>
        Path.Combine(Archive(change.Id), "view", Path.GetRelativePath(NativeLayoutState.LibraryPath, live));

    // Do not follow a replaced destination directory, even when resuming an interrupted operation.
    private static void CheckDestinations(SourceChange change)
    {
        var series = change.Before.Layout.SeriesPath;
        if (Path.GetDirectoryName(series) != NativeLayoutState.LibraryPath
            || new DirectoryInfo(NativeLayoutState.LibraryPath).LinkTarget is not null
            || new DirectoryInfo(series).LinkTarget is not null)
            throw new IOException("The generated series folder changed.");
        foreach (var path in change.Retire.Concat(change.Install.Keys))
        {
            if (path == series && !change.Install.ContainsKey(path)) continue;
            if (Path.GetFullPath(path) != path || !NativeViewBuilder.IsBelow(path, series)
                || new DirectoryInfo(Path.GetDirectoryName(path)!).LinkTarget is not null)
                throw new IOException("A maintenance destination is outside the native view.");
        }
        foreach (var season in change.Before.Layout.Seasons)
        {
            var directory = SeasonFolder(season);
            if (Path.GetDirectoryName(directory) != series || new DirectoryInfo(directory).LinkTarget is not null)
                throw new IOException("The generated season folder changed.");
        }
    }

    private static void CheckLinks(SourceChange change)
    {
        CheckDestinations(change);
        var layout = change.Before.Layout;
        foreach (var video in layout.Seasons.SelectMany(s => s.Videos))
        {
            var actual = new FileInfo(video.TargetPath).LinkTarget;
            if (actual != video.SourcePath
                && !(change.Install.TryGetValue(video.TargetPath, out var replacement) && actual == replacement))
                throw new IOException("The registered video link changed.");
        }
        foreach (var path in change.Install.Keys)
            if (Exists(path) && !change.Retire.Contains(path, StringComparer.Ordinal))
                throw new IOException("An unregistered file occupies a replacement path.");
        foreach (var path in change.Retire.Where(Directory.Exists))
        {
            var videos = layout.Seasons.SelectMany(s => s.Videos).Select(v => v.TargetPath)
                .Where(p => NativeViewBuilder.IsBelow(p, path));
            if (!NativeViewBuilder.SourceVideos(path).SetEquals(videos))
                throw new IOException("The generated folder contains unregistered videos.");
        }
    }

    private void RecheckIntent(SourceChange change, FranchiseCatalog expected, bool linksOnly = false)
    {
        var config = Plugin.Instance.Configuration;
        var (name, _, locations) = Library();
        CheckPlayback(change);
        if ((!linksOnly && ScanRunning()) || name != change.Before.Layout.LibraryName
            || !config.EnableAutomaticUpdates || config.PreviewFranchiseIds.Length != 0
            || !InScope(change.Before.Guide!, config.AutomaticFranchiseIds.ToHashSet(StringComparer.Ordinal))
            || NativeLibraryPlan.FindSource(locations) != change.Root
            || !locations.Contains(NativeLayoutState.LibraryPath, StringComparer.Ordinal))
            throw new InvalidOperationException("The library is busy or its update scope changed.");
        var catalog = FranchiseCatalog.Read(Path.Combine(change.Root, FranchiseCatalog.FileName), state.Registry());
        if (JsonSerializer.Serialize(catalog, FranchiseGuide.JsonOptions) != JsonSerializer.Serialize(expected, FranchiseGuide.JsonOptions))
            throw new InvalidOperationException("The catalog changed during maintenance. Retrying with a fresh inventory.");
        CheckNewInventory(change.Before, change.After, change.PendingImports);
        foreach (var season in change.After.Layout.Seasons)
        foreach (var video in season.Videos.Where(v => change.Install.ContainsKey(v.TargetPath)))
        {
            var receipt = (catalog.Retirements ?? []).Single(r => r.Replacement is not null
                && Path.Combine(change.Root, r.Alias, r.Replacement) == video.SourcePath);
            if (new FileInfo(video.SourcePath).Length != receipt.ReplacementBytes)
                throw new IOException("The verified replacement changed during maintenance.");
        }
    }

    private static void CheckInstalledLinks(SourceChange change)
    {
        foreach (var video in change.After.Layout.Seasons.SelectMany(s => s.Videos))
            if (!File.Exists(video.TargetPath) || new FileInfo(video.TargetPath).LinkTarget != video.SourcePath)
                throw new IOException("A generated video link changed during maintenance.");
        foreach (var (target, source) in change.Install)
            if (!File.Exists(target) || new FileInfo(target).LinkTarget != source)
                throw new IOException("A replacement link changed during maintenance.");
    }

    private PlaybackRecord[] MaintenanceSnapshot(SourceChange change)
    {
        var records = new List<PlaybackRecord>();
        var items = new List<BaseItem>();
        var series = FindGroup(change.Before.Layout);
        foreach (var season in change.After.Layout.Seasons)
        foreach (var video in season.Videos)
        {
            var id = change.Stable[video.TargetPath];
            // Jellyfin can have already dropped the broken link from the index.
            // Look up that saved native ID even then. The temporary descriptor
            // is only used to read user data and is never added to the library.
            var item = library.GetItemById(id) ?? new Episode
            {
                Id = id, SeriesId = series?.Id ?? Guid.Empty, Path = video.TargetPath, IndexNumber = video.Number,
                IndexNumberEnd = video.End, ParentIndexNumber = season.Number
            };
            var feature = change.After.Features?.SingleOrDefault(f => f.EpisodePath == video.TargetPath);
            if (feature is null ? item.Path != video.TargetPath || item is not Episode
                : item.Path != feature.ExtraPath || item is not Video { ExtraType: not null })
                throw new MappingConflict("The saved native identity points to a different item.");
            items.Add(item);
            if (change.ChangedTargets?.TryGetValue(video.TargetPath, out var old) == true)
            {
                var previous = library.GetItemById(old.PreviousId) ?? new Episode
                {
                    Id = old.PreviousId, SeriesId = series?.Id ?? Guid.Empty, Path = old.PreviousPath,
                    IndexNumber = video.Number, IndexNumberEnd = video.End, ParentIndexNumber = season.Number
                };
                if (previous is not Episode || previous.Path != old.PreviousPath)
                    throw new MappingConflict("The previous playback item no longer identifies this episode.");
                items.Add(previous);
            }
        }
        foreach (var viewer in users.GetUsers())
        {
            // Single-item reads only see an item's attached data. The batch API
            // also fetches stored viewer records for a de-indexed episode ID.
            var data = userData.GetUserDataBatch(items, viewer);
            foreach (var item in items)
            {
                if (!data.TryGetValue(item.Id, out var value))
                    throw new InvalidOperationException("The viewer history could not be verified.");
                records.Add(new PlaybackRecord(viewer.Id, item.Id, item.Id, Capture(value), PlaybackSource.From(item)));
            }
        }
        return records.ToArray();
    }

    private async Task CommitMaintenance(SourceChange change, FranchiseCatalog catalog, PlaybackPlan playback, CancellationToken token)
    {
        var previous = state.Registry();
        var groups = previous.Groups.Where(g => g.Layout.SeriesPath != change.Before.Layout.SeriesPath);
        if (change.After.Layout.Seasons.Length > 0) groups = groups.Append(change.After);
        var next = new NativeRegistry(change.Id, groups.ToArray());
        SaveReceipt(playback.Before, PlaybackPath(change.Id));
        RecheckIntent(change, catalog);
        CheckLinks(change);
        token.ThrowIfCancellationRequested();
        NativeLayoutState.WriteJson(MaintenanceJournal, change);
        try
        {
            // Same-path links may already have been switched before the scan.
            // Never unlink them or roll them back to a missing source.
            CheckPlayback(change);
            SwapRetainedLinks(change);
            foreach (var path in change.Retire.Where(p => !change.Install.ContainsKey(p)))
            {
                CheckPlayback(change);
                MoveFile(path, ArchivedPath(change, path), Directory.Exists(path));
            }
            foreach (var (target, source) in change.Install)
                if (!change.Retire.Contains(target))
                    File.CreateSymbolicLink(target, source);
            CheckInstalledLinks(change);
            state.SaveRegistry(next);
            // Jellyfin skips a completely empty library root as possibly offline.
            // Only keep the plugin's own verified root visible during the final
            // retirement scan. Never mark the original media mount as available.
            using (var marker = next.Groups.Length == 0
                ? new FileStream(Path.Combine(NativeLayoutState.LibraryPath, $".empty-{change.Id:N}"),
                    FileMode.CreateNew, FileAccess.Write, FileShare.Read, 1, FileOptions.DeleteOnClose)
                : null)
            {
                await ScanLibrary(token).ConfigureAwait(false);
            }
            RecheckIntent(change, catalog);
            var layout = change.After.Layout;
            Dictionary<string, BaseItem> items = [];
            if (layout.Seasons.Length == 0)
            {
                if (FindGroup(layout) is not null) throw new InvalidOperationException("Jellyfin still lists the retired series.");
            }
            else
            {
                CheckInstalledLinks(change);
                items = VerifyNative(layout);
                var covered = layout.Seasons.Where(s => !change.PendingImports.ContainsKey(s.SourceFolder));
                if (HasOriginalReleases(layout, covered) || change.Stable.Any(p => items.GetValueOrDefault(p.Key)?.Id != p.Value))
                    throw new InvalidOperationException("Jellyfin changed a retained identity or kept a duplicate release.");
            }
            var cursors = Cursors();
            var reserved = cursors[layout.SeriesPath].RetiredSlots ?? [];
            foreach (var season in change.Before.Layout.Seasons.Where(s => layout.Seasons.All(t => t.Number != s.Number)))
                reserved[season.Number] = season.AniListId;
            cursors[layout.SeriesPath] = new SourceCursor(change.Revision, Inventory(layout), change.Stable, reserved, playback.Departed);
            var stage = CursorPath + ".next";
            WriteCursors(cursors, stage);
            CheckPlayback(change);
            ApplyPlayback(change, playback, token);
            File.Move(stage, CursorPath, true);
            File.Delete(MaintenanceJournal);
            log.LogInformation("Verified source changes for {Title} with {Count} retained episodes", layout.Title, items.Values.OfType<Episode>().Count());
        }
        catch (Exception error) when (error is not PlaybackWait && !token.IsCancellationRequested)
        {
            // RequireIdle can notice a late player in the middle of a
            // progress transfer. Keep the receipt and retry on stop.
            CheckPlayback(change);
            // The rollback scan itself signals a new check. Don't create a scan loop.
            maintenanceRetries[change.Before.Layout.SeriesPath] = (change.Revision,
                DateTime.UtcNow + AutomaticFranchiseUpdates.CatchUpInterval, error.Message);
            await RecoverMaintenance(token).ConfigureAwait(false);
            throw;
        }
    }

    private async Task RecoverMaintenance(CancellationToken token)
    {
        var change = FranchiseGuide.ReadJson<SourceChange>(MaintenanceJournal, 32 * 1024 * 1024);
        var registry = state.Registry();
        if (registry.Revision != change.Id && registry.Revision != change.PreviousRevision)
            throw new InvalidOperationException("The active registration changed during source recovery.");
        var committed = Cursors().GetValueOrDefault(change.Before.Layout.SeriesPath);
        if (registry.Revision == change.Id && committed?.Revision == change.Revision
            && committed.Inventory == Inventory(change.After.Layout))
        {
            // The cursor is the final durable write after verification.
            File.Delete(MaintenanceJournal);
            return;
        }
        CheckPlayback(change);
        if (ScanRunning()) return;
        CheckDestinations(change);
        CheckPlayback(change);
        RecoverPlayback(change);
        foreach (var (target, source) in change.Install)
            if ((!change.Retire.Contains(target) || Exists(ArchivedPath(change, target)))
                && new FileInfo(target).LinkTarget == source)
            {
                CheckPlayback(change);
                File.Delete(target);
            }
        foreach (var path in change.Retire)
        {
            var archived = ArchivedPath(change, path);
            if (!Exists(archived)) continue;
            CheckPlayback(change);
            MoveFile(archived, path, Directory.Exists(archived));
        }
        if (registry.Revision == change.Id)
            state.SaveRegistry(new NativeRegistry(change.PreviousRevision, registry.Groups
                .Where(g => g.Layout.SeriesPath != change.Before.Layout.SeriesPath).Append(change.Before).ToArray()));
        await ScanLibrary(token).ConfigureAwait(false);
        File.Delete(MaintenanceJournal);
    }
}
