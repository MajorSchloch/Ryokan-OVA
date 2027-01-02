using System.Security.Cryptography;
using System.Text.Json;
using MediaBrowser.Model.Dto;

namespace Jellyfin.Plugin.RyokanCompanion;

// The integration never receives paths, user IDs, timestamps or individual playback data.
internal sealed record ProgressDecision(string Id, int SourceProviderId, string Title, int Episode, int End,
    int Conflicts, string CurrentFormat, string ReplacementFormat);

public sealed partial class NativeFranchiseMigration
{
    private sealed record PlaybackPlan(PlaybackRecord[] Before, PlaybackRecord[] After,
        Dictionary<Guid, Dictionary<Guid, string>> Departed);

    private static PlaybackRecord[] ReadReceipt(string path) =>
        FranchiseGuide.ReadJson<PlaybackRecord[]>(path, 64 * 1024 * 1024);

    private static void SaveReceipt(PlaybackRecord[] records, string? path = null)
    {
        path ??= Path.Combine(NativeLayoutState.Folder, "playback-migration.json");
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        // Keep the original PascalCase playback format across upgrades and rollbacks.
        NativeLayoutState.WriteJson(path, records, JsonSerializerOptions.Default);
    }

    private static string Fingerprint(object value) =>
        Convert.ToHexString(SHA256.HashData(JsonSerializer.SerializeToUtf8Bytes(value, FranchiseGuide.JsonOptions)));

    private static bool HasPosition(UpdateUserItemDataDto data) =>
        data.Played == true || data.PlaybackPositionTicks > 0;

    private static UpdateUserItemDataDto Combine(UpdateUserItemDataDto position, UpdateUserItemDataDto other) => new()
    {
        Played = position.Played,
        PlaybackPositionTicks = position.PlaybackPositionTicks,
        PlayCount = Math.Max(position.PlayCount ?? 0, other.PlayCount ?? 0),
        LastPlayedDate = Nullable.Compare(position.LastPlayedDate, other.LastPlayedDate) >= 0
            ? position.LastPlayedDate : other.LastPlayedDate,
        IsFavorite = position.IsFavorite == true || other.IsFavorite == true
    };

    // Plan the entire group before moving links. Changing the real extension also
    // changes Jellyfin's item ID. A previously used extension can already have
    // viewer data, even when the old item has disappeared from the library.
    private PlaybackPlan? PlanPlayback(SourceChange change, SourceCursor cursor, SyncPass pass)
    {
        CheckLinks(change);
        var before = MaintenanceSnapshot(change);
        var departed = cursor.Departed?.ToDictionary() ?? [];
        if (change.ChangedTargets is not { Count: > 0 } targets)
            return new(before, before, departed);

        var rows = before.ToLookup(r => r.NativeId);
        var kept = change.Stable.Values.ToHashSet();
        var after = before.Where(r => kept.Contains(r.NativeId))
            .ToDictionary(r => (r.NativeId, r.UserId));
        var questions = new List<ProgressDecision>();
        var guide = change.Before.Guide!;
        foreach (var season in change.After.Layout.Seasons)
        foreach (var video in season.Videos)
        {
            if (!targets.TryGetValue(video.TargetPath, out var old)) continue;
            var id = change.Stable[video.TargetPath];
            var release = guide.Releases.Single(r => r.AniListId == season.AniListId);
            var prior = rows[old.PreviousId].OrderBy(r => r.UserId).ToArray();
            var returning = rows[id].OrderBy(r => r.UserId).ToArray();
            var provider = release.SourceProviderId!.Value;
            string Stamp(PlaybackRecord row) => Fingerprint(new
            {
                provider, release.AniListId, season.Number, episode = video.Number, video.End, row.Data
            });
            departed.Remove(id, out var baseline);
            departed[old.PreviousId] = prior.Where(r => HasHistory(r.Data)).ToDictionary(r => r.UserId, Stamp);

            // An untouched copy left by a previous MP4 → MKV switch is stale,
            // even if the viewer later deliberately reset their watched flag.
            var conflicts = new List<PlaybackRecord>();
            foreach (var previous in prior)
            {
                var destination = after[(id, previous.UserId)];
                if (EqualProgress(previous.Data, destination.Data)) continue;
                if (baseline?.GetValueOrDefault(previous.UserId) == Stamp(destination))
                {
                    after[(id, previous.UserId)] = previous with { NativeId = id };
                    continue;
                }
                if (HasPosition(previous.Data) && HasPosition(destination.Data)
                    && (previous.Data.Played != destination.Data.Played
                        || previous.Data.PlaybackPositionTicks != destination.Data.PlaybackPositionTicks))
                {
                    conflicts.Add(previous);
                    continue;
                }
                var merged = HasPosition(previous.Data)
                    ? Combine(previous.Data, destination.Data) : Combine(destination.Data, previous.Data);
                after[(id, previous.UserId)] = destination with { Data = merged };
            }
            if (conflicts.Count == 0) continue;
            var key = Fingerprint(new
            {
                cursor.Inventory, change.Root, old, id, provider, video, prior, returning,
                viewers = conflicts.Select(r => r.UserId), scope = SyncHealth.Scope(Plugin.Instance.Configuration)
            });
            switch (Health.Answer(key))
            {
                case "current":
                    foreach (var previous in conflicts) after[(id, previous.UserId)] = previous with { NativeId = id };
                    break;
                case "returning":
                    break;
                default:
                    questions.Add(new(key, provider, string.Concat(release.Title.Where(c => !char.IsControl(c))),
                        video.Number, video.End ?? video.Number, conflicts.Count,
                        Path.GetExtension(old.PreviousPath)[1..].ToLowerInvariant(),
                        Path.GetExtension(video.TargetPath)[1..].ToLowerInvariant()));
                    break;
            }
        }
        if (questions.Count == 0) return new(before, after.Values.ToArray(), departed);
        pass.Decisions.AddRange(questions);
        return null;
    }

    private void ApplyPlayback(SourceChange change, PlaybackPlan plan, CancellationToken token)
    {
        if (change.ChangedTargets is { Count: > 0 })
        {
            // The scan takes time. Re-read both sides and all viewers before the
            // first write, then guard each destination again during the transfer.
            var baseline = plan.Before.ToDictionary(r => (r.UserId, r.NativeId), r => r.Data);
            var fresh = MaintenanceSnapshot(change);
            if (fresh.Length != baseline.Count || fresh.Any(r =>
                !baseline.TryGetValue((r.UserId, r.NativeId), out var prior) || !EqualProgress(prior, r.Data)))
                throw new InvalidOperationException("Playback changed while indexing the replacement.");
            // Jellyfin can attach the outgoing episode's progress by its show
            // and number while retaining separate history by ID. Recheck
            // every record on save. A journal match only authorizes keeping
            // already-attached progress if both stored snapshots were empty.
            var destinations = change.ChangedTargets.Keys.Select(path => change.Stable[path]).ToHashSet();
            var writes = new List<PlaybackRecord>();
            for (var i = 0; i < plan.After.Length; i++)
            {
                var record = plan.After[i];
                if (!destinations.Contains(record.NativeId)) continue;
                var (viewer, item) = PlaybackTarget(record);
                var actual = Capture(userData.GetUserData(viewer, item));
                var original = change.ChangedTargets[item.Path].PreviousId;
                var returning = baseline[(record.UserId, record.NativeId)];
                var outgoing = baseline[(record.UserId, original)];
                if (!HasHistory(returning) && !HasHistory(outgoing) && HasHistory(actual)
                    && ConfirmAttachedProgress(change, item.Path, record.UserId, actual))
                {
                    plan.After[i] = record with { Data = actual };
                    continue;
                }
                if (!EqualProgress(actual, returning) && !EqualProgress(actual, outgoing))
                    throw new InvalidOperationException("The indexed episode has unexpected playback progress.");
                baseline[(record.UserId, record.NativeId)] = actual;
                writes.Add(record);
            }
            RequireIdle(plan.Before.Select(r => r.NativeId));
            token.ThrowIfCancellationRequested();
            SaveReceipt(writes.ToArray(), PendingPlayback(change));
            TransferProgress(writes, CancellationToken.None, baseline, requireBaseline: true);
        }
        VerifyProgress(plan.After);
    }

    private static string PendingPlayback(SourceChange change) => Path.Combine(Archive(change.Id), "transfers.json");

    // Roll back only confirmed writes to the new ID. The old ID is never a
    // write target. A later viewer edit must win over the archived snapshot.
    private void RecoverPlayback(SourceChange change)
    {
        var path = PendingPlayback(change);
        if (!File.Exists(path) || change.ChangedTargets is not { Count: > 0 } targets) return;
        var prior = ReadReceipt(PlaybackPath(change.Id))
            .ToDictionary(r => (r.UserId, r.NativeId));
        var intended = ReadReceipt(path);
        foreach (var record in intended)
        {
            if (users.GetUserById(record.UserId) is not { } viewer
                || library.GetItemById(record.NativeId) is not MediaBrowser.Controller.Entities.TV.Episode item
                || !targets.ContainsKey(item.Path) || change.Stable[item.Path] != item.Id
                || !prior.TryGetValue((record.UserId, item.Id), out var saved)
                || EqualProgress(record.Data, saved.Data)) continue;
            var stored = userData.GetUserDataBatch([item], viewer);
            if (!stored.TryGetValue(item.Id, out var value) || !EqualProgress(Capture(value), record.Data)
                || !EqualProgress(Capture(userData.GetUserData(viewer, item)), record.Data)) continue;
            TransferProgress([saved], CancellationToken.None,
                new Dictionary<(Guid, Guid), UpdateUserItemDataDto> { [(record.UserId, item.Id)] = record.Data },
                requireBaseline: true);
        }
        File.Delete(path);
    }
}
