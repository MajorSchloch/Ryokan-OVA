namespace Jellyfin.Plugin.RyokanCompanion;

// Only fixed categories and catalog titles reach the dashboard. Exceptions may
// contain private paths, viewer data or credentials and stay in the local log.
internal enum SyncProblem
{
    Playback, Indexing, Storage, Source, Mapping, Special, Progress, Storyline,
    WatchOrder, Activation, Recovery, Catalog, Library, Export, Check, Metadata, History, Tracks
}

internal sealed class MappingConflict(string message, SyncProblem problem = SyncProblem.Mapping)
    : InvalidOperationException(message)
{
    internal SyncProblem Problem => problem;
}

internal enum SyncState { Starting, Busy, Scanning, Recovering, Disabled, Setup, Preview, Unavailable, Updating, Checked, Failed, WaitingForPlayback }

internal enum SyncAction { Added, Replaced, Removed, Position, SeasonPosition, Title, Label, Metadata, Artwork, Subtitles, Tracks, Storyline, WatchOrder }
internal sealed record AutomaticChange(string Title, string Kind, int Count, DateTimeOffset At);

// Only aggregate outcomes from an indexed handoff reach the admin page.
internal sealed record ReplacementCheck(string Title, int Season, int Episode, bool SameItem,
    string History, string Resume, string Audio, string Subtitles, DateTimeOffset At);

internal sealed record VerifiedChange(string Title, int Replaced, int Removed, DateTimeOffset At);
internal sealed record MetadataStatus(string Title, string[] Kept, string[] Conflicts);

internal sealed class SyncPass
{
    internal Dictionary<string, OrderStatus>? Order { get; set; }
    internal bool LayoutChanged { get; set; }
    internal bool FoldersOnly { get; set; }
    internal int? Registered { get; set; }
    internal readonly List<ReplacementCheck> Replacements = [];
    internal VerifiedChange? Change { get; set; }
    internal readonly Dictionary<(string Id, SyncAction Action), AutomaticChange> Changes = new();
    internal void Record(string id, string title, SyncAction action, int count = 1)
    {
        if (count <= 0) return;
        var key = (id, action);
        Changes[key] = new(title, action.ToString(), count + (Changes.GetValueOrDefault(key)?.Count ?? 0), DateTimeOffset.UtcNow);
    }

    internal void Record(FranchiseGuide guide, SyncAction action, int count = 1) =>
        Record(guide.FranchiseId, guide.Title, action, count);
    internal readonly Dictionary<(string Id, SyncProblem Problem), string> Findings = new();
    // Informational waits must not block checks (especially the re-probe
    // that supplies the stream index needed to finish track reconciliation).
    internal readonly Dictionary<(string Id, SyncProblem Problem), string> Waiting = new();
    internal readonly Dictionary<string, string> PlaybackWork = new();

    internal void DeferPlayback(string id, string title, string work)
    {
        Report(id, title, SyncProblem.Playback);
        PlaybackWork[id] = work;
    }

    internal void DeferPlayback(FranchiseGuide guide, string work) =>
        DeferPlayback(guide.FranchiseId, guide.Title, work);

    internal readonly HashSet<string> DeferredMaintenance = new(StringComparer.Ordinal);
    internal readonly List<ProgressDecision> Decisions = [];
    internal readonly Dictionary<string, MetadataStatus> Metadata = new();
    internal HashSet<string>? MetadataScope { get; set; }

    internal void Report(FranchiseGuide guide, SyncProblem problem) => Report(guide.FranchiseId, guide.Title, problem);

    internal void Report(string id, string title, SyncProblem problem) => Findings[(id, problem)] = title;
}

// The background worker is the sole publisher. Reading the dashboard never
// acquires the migration semaphore or opens the library, journal or media.
internal sealed class SyncHealth
{
    private sealed record Observation(string Title, DateTimeOffset Since, bool Review, string? Work);
    private readonly object gate = new();
    private readonly Dictionary<(string Id, SyncProblem Problem), Observation> observations = new();
    private readonly Dictionary<string, MetadataStatus> metadata = new();
    private DateTimeOffset? started, finished, lastFull;
    private (int Verified, int Waiting, int Conflicts, DateTimeOffset At)? order;
    private SyncState status = SyncState.Starting;
    private int? registered;
    private VerifiedChange? lastChange;
    private AutomaticChange[] recent = [];
    private ReplacementCheck[] replacements = [];
    private string? scope;

    internal static string Scope(CompanionConfiguration config) =>
        System.Text.Json.JsonSerializer.Serialize(new { config.LibraryName, config.AutomaticFranchiseIds,
            config.PreviewFranchiseIds, config.NativeWatchOrderFranchiseIds, config.EnableAutomaticUpdates });

    internal bool IsCaughtUp()
    {
        lock (gate)
        {
            return status == SyncState.Checked && lastFull.HasValue
                && DateTimeOffset.UtcNow - lastFull < AutomaticFranchiseUpdates.CatchUpInterval
                && observations.Count == 0 && decisions.Length == 0;
        }
    }

    internal void Begin(CompanionConfiguration config)
    {
        lock (gate)
        {
            var next = Scope(config);
            if (next != scope)
            {
                observations.Clear();
                metadata.Clear();
                finished = lastFull = null;
                order = null;
                registered = null;
                lastChange = null;
                recent = [];
                replacements = [];
                status = SyncState.Starting;
                scope = next;
                decisions = [];
            }
            started = DateTimeOffset.UtcNow;
        }
    }

    internal void Finish(SyncPass pass, SyncState result)
    {
        lock (gate)
        {
            var now = DateTimeOffset.UtcNow;
            started = null;
            finished = now;
            status = result;
            registered = pass.Registered ?? registered;
            if (pass.LayoutChanged)
            {
                order = null;
                foreach (var key in pass.Waiting.Keys.Where(key => key.Problem == SyncProblem.WatchOrder).ToArray())
                    pass.Waiting.Remove(key);
            }
            foreach (var (key, title) in pass.Waiting) pass.Findings[key] = title;
            lastChange = pass.Change ?? lastChange;
            // Only completed writes are reported. Bound the history and forget
            // titles on a scope change. No viewer or file details leave the worker.
            if (pass.Replacements.Count != 0)
                replacements = pass.Replacements.AsEnumerable().Reverse().Concat(replacements).Take(12).ToArray();
            if (pass.Changes.Count != 0)
                recent = pass.Changes.Values.OrderByDescending(c => c.At).Concat(recent).Take(12).ToArray();
            // A busy worker, an interrupted pass or a single maintenance operation
            // cannot prove an earlier hold elsewhere in the library has cleared.
            if (result == SyncState.Checked && !pass.FoldersOnly)
            {
                // Publish only after episode updates. A local metadata edit
                // cannot block unrelated episode work or request a playback decision.
                if (pass.MetadataScope is { } active)
                    foreach (var id in metadata.Keys.Except(active).ToArray()) metadata.Remove(id);
                foreach (var (id, info) in pass.Metadata) metadata[id] = info;
                foreach (var (id, info) in metadata)
                    if (info.Conflicts.Length != 0) pass.Report(id, info.Title, SyncProblem.Metadata);
                decisions = pass.Decisions.ToArray();
                if (pass.Order is { } audit)
                {
                    foreach (var (id, problem) in pass.Findings.Keys)
                        if (problem == SyncProblem.WatchOrder && audit.ContainsKey(id)) audit[id] = OrderStatus.Conflict;
                    order = (audit.Values.Count(v => v == OrderStatus.Verified),
                        audit.Values.Count(v => v == OrderStatus.Waiting),
                        audit.Values.Count(v => v == OrderStatus.Conflict), now);
                }
                lastFull = now;
                foreach (var key in observations.Keys.Except(pass.Findings.Keys).ToArray()) observations.Remove(key);
            }
            foreach (var (key, title) in pass.Findings)
            {
                var since = observations.GetValueOrDefault(key)?.Since ?? now;
                bool review = key.Problem switch
                {
                    SyncProblem.Playback or SyncProblem.Tracks => false,
                    SyncProblem.Mapping or SyncProblem.Special or SyncProblem.Progress or SyncProblem.Library or SyncProblem.Export
                        or SyncProblem.Metadata or SyncProblem.History => true,
                    _ => now - since >= AutomaticFranchiseUpdates.CatchUpInterval
                };
                observations[key] = new(title, since, review, key.Problem == SyncProblem.Playback
                    ? pass.PlaybackWork.GetValueOrDefault(key.Id) ?? "Library update" : null);
            }
        }
    }

    private static string AnswersPath => Path.Combine(NativeLayoutState.Folder, "playback-choices.json");
    private Dictionary<string, string>? answers;
    private ProgressDecision[] decisions = [];
    internal event Action? DecisionSubmitted;

    internal string? Answer(string id)
    {
        lock (gate)
        {
            answers ??= File.Exists(AnswersPath)
                ? FranchiseGuide.ReadJson<Dictionary<string, string>>(AnswersPath, 4 * 1024 * 1024) : [];
            return answers.GetValueOrDefault(id);
        }
    }

    internal ProgressDecision[] Decisions(CompanionConfiguration config)
    {
        lock (gate)
        {
            if (scope != Scope(config) || !config.EnableAutomaticUpdates || config.PreviewFranchiseIds.Length != 0
                || status != SyncState.Checked || DateTimeOffset.UtcNow - lastFull > AutomaticFranchiseUpdates.CatchUpInterval * 2)
                return [];
            return decisions.Where(d => Answer(d.Id) is null).ToArray();
        }
    }

    // Store only the choice and its exact evidence fingerprint. The worker
    // must rebuild that same fingerprint before the choice can affect anything.
    internal bool Submit(CompanionConfiguration config, string id, string choice)
    {
        lock (gate)
        {
            if (started.HasValue || choice is not ("current" or "returning")
                || !Decisions(config).Any(d => d.Id == id)) return false;
            // A complete pass can still defer this group for playback, indexing
            // or an unavailable mount. Retain the answer until its exact inputs
            // can be rechecked. A new receipt or history has a different key.
            var next = answers!.TakeLast(4095).ToDictionary();
            next[id] = choice;
            NativeLayoutState.WriteJson(AnswersPath, next);
            answers = next;
        }
        DecisionSubmitted?.Invoke();
        return true;
    }

    internal object Read(CompanionConfiguration config)
    {
        lock (gate)
        {
            var current = scope == Scope(config);
            var now = DateTimeOffset.UtcNow;
            var interval = AutomaticFranchiseUpdates.CatchUpInterval;
            var mode = !config.EnableAutomaticUpdates ? SyncState.Disabled
                : config.PreviewFranchiseIds is not { Length: 0 } ? SyncState.Preview
                : current ? status : SyncState.Starting;
            return new
            {
                library = config.LibraryName,
                limited = config.AutomaticFranchiseIds is { Length: > 0 },
                status = mode.ToString(),
                running = current && started.HasValue,
                stale = current && now - (started ?? finished) > interval * 2,
                lastAttempt = current ? finished : null,
                lastFullCheck = current ? lastFull : null,
                intervalMinutes = (int)interval.TotalMinutes,
                registered = current ? registered : null,
                playbackOrder = current && order is { } check ? new
                {
                    check.Verified, check.Waiting, check.Conflicts, check.At
                } : null,
                lastChange = current ? lastChange : null,
                recentChanges = current ? recent : [],
                replacementChecks = current ? replacements : [],
                protectedMetadata = metadata.Values.Where(m => current && m.Kept.Length > 0)
                    .OrderBy(m => m.Title).Select(m => new { m.Title, fields = m.Kept }).ToArray(),
                issues = observations.Where(_ => current).Select(pair => new
                {
                    pair.Value.Title, kind = pair.Key.Problem.ToString(), pair.Value.Since, pair.Value.Review,
                    pair.Value.Work,
                    fields = pair.Key.Problem == SyncProblem.Metadata ? metadata[pair.Key.Id].Conflicts : null
                }).OrderByDescending(item => item.Review).ThenBy(item => item.Title).ToArray()
            };
        }
    }
}
