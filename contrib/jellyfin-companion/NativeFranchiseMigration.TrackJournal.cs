using System.Security.Cryptography;
using System.Text.Json;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Model.Dto;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    // One short-lived receipt per destination. A torn or unreadable file
    // must not discard choices for other episodes or produce a review case.
    private sealed record TrackReceipt(TrackChange Change, string Digest);
    private const int TrackReceiptLimit = 1024 * 1024;
    private bool tracksLoaded;

    private static string TrackPath(string target) =>
        Path.Combine(NativeLayoutState.Folder, $"track-choice-{Fingerprint(target)}.json");

    private static string TrackDestination(string original, string staged) =>
        Path.ChangeExtension(original, Path.GetExtension(staged[..^".ryokan-new".Length]));

    private bool TrackIdentity(SourceCursor cursor, string target, Guid id, TrackChange change)
    {
        if (cursor.Revision < change.Revision) return false;
        if (target == change.OriginalTarget) return id == change.Original;
        // A container switch needs a completed maintenance transfer. Never
        // infer a new item's owner from a coincidentally similar file name.
        return cursor.Revision > change.Revision && cursor.Departed?.ContainsKey(change.Original) == true
            && !cursor.Episodes.ContainsKey(change.OriginalTarget)
            && library.GetNewItemId(target, typeof(Episode)) == id;
    }

    // Following a restart Jellyfin may have pruned the outgoing ID before the
    // batch query, yet reattach its progress by episode number after indexing.
    // Confirm the *existing* data. Never replay a position from this receipt.
    private bool ConfirmAttachedProgress(SourceChange change, string target, Guid viewer, UpdateUserItemDataDto actual)
    {
        if (!pendingTracks.TryGetValue(target, out var saved) || DateTime.UtcNow >= saved.Until
            || change.ChangedTargets?.GetValueOrDefault(target) is not { } old
            || old.PreviousId != saved.Original || old.PreviousPath != saved.OriginalTarget
            || old.Receipt <= saved.Revision || saved.Series != change.Before.Layout.SeriesPath
            || saved.Franchise != change.Before.Layout.FranchiseId || File.Exists(saved.Staged)
            || change.Before.Guide!.Releases.Single(r => r.AniListId == saved.Release).SourceProviderId != saved.Provider
            || !saved.Viewers.Any(c => c.UserId == viewer && c.Progress == Fingerprint(actual))) return false;
        var video = change.After.Layout.Seasons.Where(s => s.AniListId == saved.Release)
            .SelectMany(s => s.Videos).SingleOrDefault(v => v.TargetPath == target);
        return video?.Number == saved.Number && Path.GetDirectoryName(video.SourcePath) == Path.GetDirectoryName(saved.Staged)
            && MatchesStage(new FileInfo(video.SourcePath), saved);
    }

    // Ryokan renames the staged file. Check a bounded sample as well as size
    // and mtime so a stale handoff cannot match an unrelated same-size encode.
    private static string TrackSample(FileInfo file)
    {
        using var stream = file.OpenRead();
        Span<byte> block = stackalloc byte[4096];
        using var hash = IncrementalHash.CreateHash(HashAlgorithmName.SHA256);
        var last = Math.Max(0, stream.Length - block.Length);
        foreach (var offset in new[] { 0, last / 2, last }.Distinct())
        {
            stream.Position = offset;
            var sample = block[..(int)Math.Min(block.Length, stream.Length)];
            stream.ReadExactly(sample);
            hash.AppendData(sample);
        }
        return Convert.ToHexString(hash.GetHashAndReset());
    }

    private static bool MatchesStage(FileInfo file, TrackChange change) =>
        file.Exists && file.LinkTarget is null && file.Length == change.Bytes
        && file.LastWriteTimeUtc == change.Modified && TrackSample(file) == change.Sample;

    private void SaveTracks(string target, TrackChange change)
    {
        var receipt = new TrackReceipt(change, Fingerprint(change));
        if (JsonSerializer.SerializeToUtf8Bytes(receipt, FranchiseGuide.JsonOptions).Length > TrackReceiptLimit)
            throw new IOException("Track selections exceed the supported size.");
        var path = TrackPath(target);
        File.Delete(path + ".tmp");
        NativeLayoutState.WriteJson(path, receipt);
        pendingTracks[target] = change;
    }

    private void ForgetTracks(string target)
    {
        File.Delete(TrackPath(target));
        pendingTracks.Remove(target);
    }

    private bool LoadTrackChanges()
    {
        try
        {
            if (!tracksLoaded && Directory.Exists(NativeLayoutState.Folder))
            {
                foreach (var path in Directory.EnumerateFiles(NativeLayoutState.Folder, "track-choice-*.json*"))
                {
                    var name = Path.GetFileName(path)["track-choice-".Length..];
                    if (name.Length < 64 || !name[..64].All(char.IsAsciiHexDigitUpper)) continue;
                    if (name[64..] == ".json.tmp") { File.Delete(path); continue; }
                    if (name[64..] != ".json") continue;
                    try
                    {
                        if (new FileInfo(path).LinkTarget is not null) throw new InvalidDataException();
                        var receipt = FranchiseGuide.ReadJson<TrackReceipt>(path, TrackReceiptLimit);
                        var change = receipt.Change;
                        if (change is null || receipt.Digest != Fingerprint(change)
                            || change.Staged?.EndsWith(".ryokan-new", StringComparison.Ordinal) != true
                            || string.IsNullOrEmpty(change.OriginalTarget) || change.Original == Guid.Empty
                            || change.Before is null || change.Viewers is null
                            || (change.Viewers.Length == 0 && change.Baseline is null))
                            throw new InvalidDataException();
                        var target = TrackDestination(change.OriginalTarget, change.Staged);
                        if (path != TrackPath(target)) throw new InvalidDataException();
                        pendingTracks[target] = change;
                    }
                    catch (Exception error) when (error is JsonException or InvalidDataException or ArgumentException)
                    {
                        log.LogWarning("Discarding an invalid replacement track receipt. Viewer data is unchanged.");
                        File.Delete(path);
                    }
                }
            }
            tracksLoaded = true;
            foreach (var (target, change) in pendingTracks)
                if (DateTime.UtcNow >= change.Until) ForgetTracks(target);
            return true;
        }
        catch (Exception error) when (error is IOException or UnauthorizedAccessException)
        {
            log.LogWarning(error, "Will retry reading pending replacement tracks.");
            return false;
        }
    }
}
