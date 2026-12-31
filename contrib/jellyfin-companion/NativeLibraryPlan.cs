using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Library;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

internal sealed record NativeMove(string RelativePath, bool Directory);
internal sealed record FranchiseChange(NativeRegistration? Previous, NativeRegistration Next, NativeMove[] Moves);

internal sealed record NativeLibraryPlan(
    Guid Id, Guid PreviousRevision, string LibraryName, string SourceRoot,
    FranchiseChange[] Changes, string[] Held, string[]? PreviewFranchiseIds = null, bool Automatic = false)
{
    internal static string PlanPath => Path.Combine(NativeLayoutState.PreviewPath, "plan.json");
    internal static string ApplyingPath => Path.Combine(NativeLayoutState.PreviewPath, "applying");
    internal static string RollbackPath => Path.Combine(NativeLayoutState.PreviewPath, "rollback.json");

    internal static string? FindSource(IEnumerable<string> locations) =>
        locations.Where(location => File.Exists(Path.Combine(location, FranchiseCatalog.FileName))).SingleOrDefault();

    internal static NativeLibraryPlan Read() =>
        FranchiseGuide.ReadJson<NativeLibraryPlan>(PlanPath, 64 * 1024 * 1024);

    internal void VerifyScope(string[] configuredIds)
    {
        ArgumentNullException.ThrowIfNull(configuredIds);
        var selected = (PreviewFranchiseIds ?? []).ToHashSet(StringComparer.Ordinal);
        var permitted = configuredIds.ToHashSet(StringComparer.Ordinal);
        if (Automatic && permitted.Count > 0)
        {
            foreach (var change in Changes)
                if (change.Next.Guide is { ParentFranchiseId: { } parent } child && permitted.Contains(parent))
                    permitted.Add(child.FranchiseId);
        }
        var valid = Automatic ? selected.Count > 0 && (permitted.Count == 0 || selected.IsSubsetOf(permitted))
            : selected.SetEquals(permitted);
        if (!valid || (selected.Count > 0 && Changes.Any(change => change.Next.Guide is not { } guide
            || (!selected.Contains(guide.FranchiseId) && (guide.ParentFranchiseId is null || !selected.Contains(guide.ParentFranchiseId))))))
        {
            throw new InvalidOperationException("The library preview does not match the configured franchise scope. Prepare a fresh preview.");
        }
    }

    internal NativeRegistry Registry(NativeRegistry current, IReadOnlyCollection<FranchiseChange>? accepted = null)
    {
        accepted ??= Changes;
        var changed = accepted.Select(change => change.Next.Layout.SeriesPath).ToHashSet(StringComparer.Ordinal);
        return new NativeRegistry(Id, current.Groups.Where(group => !changed.Contains(group.Layout.SeriesPath))
            .Concat(accepted.Select(change => change.Next)).ToArray());
    }

    internal static NativeLibraryPlan Build(
        string name, string sourceRoot, FranchiseCatalog catalog, NativeRegistry active, string[] configuredIds,
        IReadOnlyList<Series> sources, ILibraryManager library, ILogger log, FranchiseChange[]? retry = null, bool automatic = false, SyncPass? pass = null)
    {
        if (File.Exists(ApplyingPath) || File.Exists(RollbackPath))
        {
            throw new InvalidOperationException("Finish the previous library activation before preparing another preview.");
        }

        ArgumentNullException.ThrowIfNull(configuredIds);
        var known = catalog.Franchises.Select(guide => guide.FranchiseId).ToHashSet(StringComparer.Ordinal);
        var requested = configuredIds.ToHashSet(StringComparer.Ordinal);
        var retryLayouts = retry?.ToDictionary(change => change.Next.Guide!.FranchiseId, change => change.Next.Layout, StringComparer.Ordinal);
        if (retryLayouts is null && (requested.Count != configuredIds.Length || !requested.IsSubsetOf(known)))
        {
            throw new InvalidOperationException("Each configured preview franchise ID must identify a different franchise in the Ryokan catalog.");
        }

        Directory.CreateDirectory(NativeLayoutState.Folder);
        var temporary = Path.Combine(NativeLayoutState.Folder, ".preview-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(temporary);
        var changes = new List<FranchiseChange>();
        var held = new List<string>();
        if (retryLayouts is not null)
        {
            foreach (var id in retryLayouts.Keys.Where(id => !known.Contains(id)))
            {
                pass?.Report(id, retryLayouts[id].Title, SyncProblem.Activation);
                held.Add($"{retryLayouts[id].Title}: The franchise is missing from the current Ryokan catalog.");
            }
        }
        var claimed = new HashSet<string>(StringComparer.Ordinal);
        var sharedAliases = catalog.Franchises.SelectMany(guide => guide.Releases)
            .Where(release => release.Alias is not null)
            .GroupBy(release => release.Alias!, StringComparer.Ordinal)
            .Where(group => group.Count() > 1)
            .Select(group => group.Key)
            .ToHashSet(StringComparer.Ordinal);
        try
        {
            foreach (var guide in catalog.Franchises.Where(guide => retryLayouts is not null
                ? retryLayouts.ContainsKey(guide.FranchiseId) : requested.Count == 0 || requested.Contains(guide.FranchiseId)
                    // The automatic list already filtered each child for playback and readiness.
                    || (!automatic && guide.ParentFranchiseId is { } parent && requested.Contains(parent))))
            {
                var stage = GroupPath(temporary, changes.Count);
                try
                {
                    if (guide.Releases.Any(release => release.Alias is not null && sharedAliases.Contains(release.Alias)))
                    {
                        throw new MappingConflict("An original release alias appears more than once.");
                    }
                    var previous = PreviousRegistration(guide, active, name);
                    var target = previous?.Layout.SeriesPath ??
                        Path.Combine(NativeLayoutState.LibraryPath, guide.FranchiseId.Replace(':', '-'));
                    if (!NativeViewBuilder.IsBelow(target, NativeLayoutState.LibraryPath)
                        || !claimed.Add(target) || (previous is null && Directory.Exists(target)))
                    {
                        throw new InvalidOperationException("The native series folder is already assigned.");
                    }

                    var layout = NativeViewBuilder.BuildGroup(guide, name, target, stage, sources, library, sourceRoot, previous?.Layout);
                    if (retryLayouts is not null && (layout is null || !PreservesApprovedReleases(retryLayouts[guide.FranchiseId], layout)))
                    {
                        throw new InvalidOperationException("The fresh preview changes an approved release or episode mapping.");
                    }
                    if (layout is null)
                    {
                        RemoveStage(stage);
                        continue;
                    }

                    NativeMove[] moves = !Directory.Exists(stage) ? []
                        : previous is null ? [new NativeMove("", true)] : GetMoves(stage, target, "").ToArray();
                    var registration = new NativeRegistration(layout, guide, previous?.Features, previous?.CorrectedTitle,
                        GapFill.Record(previous, layout));
                    changes.Add(new FranchiseChange(previous, registration, moves));
                }
                catch (Exception error) when (error is InvalidOperationException or IOException or UnauthorizedAccessException or ArgumentException)
                {
                    RemoveStage(stage);
                    pass?.Report(guide, error is MappingConflict conflict ? conflict.Problem : SyncProblem.Activation);
                    held.Add($"{guide.Title}: {error.Message}");
                    if (!automatic)
                    {
                        log.LogWarning("Held native franchise {Id} during preview: {Reason}", guide.FranchiseId, error.Message);
                    }
                }
            }

            var plan = new NativeLibraryPlan(Guid.NewGuid(), active.Revision, name, sourceRoot, changes.ToArray(), held.ToArray(), configuredIds, automatic);
            NativeLayoutState.WriteJson(Path.Combine(temporary, "plan.json"), plan);
            RemoveStage(NativeLayoutState.PreviewPath);
            Directory.Move(temporary, NativeLayoutState.PreviewPath);
            return plan;
        }
        finally
        {
            RemoveStage(temporary);
        }
    }

    private static bool PreservesApprovedReleases(NativeLayout approved, NativeLayout fresh)
    {
        return approved.FranchiseId == fresh.FranchiseId && approved.LibraryName == fresh.LibraryName
            && approved.Title == fresh.Title && approved.SeriesPath == fresh.SeriesPath
            && approved.Seasons.Length == fresh.Seasons.Length
            && approved.Seasons.Zip(fresh.Seasons).All(pair =>
                pair.First.AniListId == pair.Second.AniListId && pair.First.Number == pair.Second.Number
                && pair.First.Title == pair.Second.Title && pair.First.SourceFolder == pair.Second.SourceFolder
                && pair.First.SourceSeasonId == pair.Second.SourceSeasonId && pair.First.IsSpecials == pair.Second.IsSpecials
                && pair.First.Videos.ToHashSet().IsSubsetOf(pair.Second.Videos));
    }

    internal static NativeRegistration? PreviousRegistration(FranchiseGuide guide, NativeRegistry active, string name)
    {
        var ids = guide.Releases.Select(release => release.AniListId).ToHashSet();
        var matches = active.Groups.Where(group => group.Layout.FranchiseId == guide.FranchiseId
            || group.Layout.Seasons.Any(season => ids.Contains(season.AniListId))).ToArray();
        if (matches.Length > 1 || matches.Any(group => group.Layout.LibraryName != name
            || group.Layout.Seasons.Any(season => !ids.Contains(season.AniListId))))
        {
            throw new MappingConflict("The catalog changes an active franchise boundary.");
        }
        return matches.SingleOrDefault();
    }

    internal static string GroupPath(string preview, int index) => Path.Combine(preview, index.ToString("D4", System.Globalization.CultureInfo.InvariantCulture));

    private static IEnumerable<NativeMove> GetMoves(string stage, string target, string relative)
    {
        foreach (var file in Directory.EnumerateFileSystemEntries(Path.Combine(stage, relative)))
        {
            var child = Path.Combine(relative, Path.GetFileName(file));
            var destination = Path.Combine(target, child);
            var directory = Directory.Exists(file) && new DirectoryInfo(file).LinkTarget is null;
            if (directory && Directory.Exists(destination))
            {
                foreach (var entry in GetMoves(stage, target, child))
                {
                    yield return entry;
                }
            }
            else
            {
                yield return new NativeMove(child, directory);
            }
        }
    }

    internal static void RemoveStage(string path)
    {
        if (Directory.Exists(path))
        {
            Directory.Delete(path, true);
        }
    }

    internal static void Complete()
    {
        // Remove the plan and its recovery marker together from the active location.
        var completed = Path.Combine(NativeLayoutState.Folder, ".completed-" + Guid.NewGuid().ToString("N"));
        Directory.Move(NativeLayoutState.PreviewPath, completed);
        RemoveStage(completed);
    }
}
