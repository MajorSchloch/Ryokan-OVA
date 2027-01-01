using System.Text.Json.Serialization;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Persistence;
using MediaBrowser.Model.Entities;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    // The operation lock serializes the private handoff journal with the
    // post-indexing check. Keep only a fingerprint of a viewer's progress.
    private sealed record Choice(Guid UserId, int? Audio, int? Subtitle, string Progress,
        [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingDefault)] bool AttachedOnly = false);
    private sealed record PlaybackBaseline(bool History, bool Resume, bool Distinct);
    private sealed record TrackChange(string Series, string Franchise, int Release, int Provider, int Number,
        long Revision, Guid Original, string OriginalTarget, string Staged, long Bytes, DateTime Modified,
        string Sample, DateTime Until, Track[] Before, Choice[] Viewers, DateTime? UnchangedSince = null,
        // Keep the canonical digest of pending receipts from earlier versions.
        [property: JsonIgnore(Condition = JsonIgnoreCondition.WhenWritingNull)] PlaybackBaseline? Baseline = null)
    {
        internal bool HasSelections => Viewers.Any(c => c.Audio.HasValue || c.Subtitle.HasValue);
    }
    private readonly Dictionary<string, TrackChange> pendingTracks = new(StringComparer.Ordinal);

    private sealed record Track(int Index, MediaStreamType Kind, string Language, string Title, bool Forced, bool HearingImpaired);

    private static Track[] Tracks(IEnumerable<MediaStream> streams) => streams
        .Where(s => s.Type is MediaStreamType.Audio or MediaStreamType.Subtitle)
        .Select(s => new Track(s.Index, s.Type, s.Language?.Trim().ToLowerInvariant() ?? "",
            s.Title?.Trim().ToLowerInvariant() ?? "", s.IsForced, s.IsHearingImpaired))
        .OrderBy(t => t.Index).ToArray();

    // Null delegates to the viewer's profile. An explicit subtitle Off (-1)
    // is independent of the file. Never guess between two same-language dubs.
    private static int? Resolve(int? index, MediaStreamType kind, Track[] before, Track[] after)
    {
        if (index is null or < 0) return index;
        if (before.Where(t => t.Kind == kind && t.Index == index).ToArray() is not [var prior]) return null;
        if (prior.Language is "" or "und" or "mul" or "zxx") return null;

        bool SameRole(Track t) => t.Kind == kind && t.Language == prior.Language
            && t.Forced == prior.Forced && t.HearingImpaired == prior.HearingImpaired;
        var candidates = after.Where(SameRole).ToArray();
        if (prior.Title.Length > 0 && before.Count(t => SameRole(t) && t.Title == prior.Title) == 1
            && candidates.Where(t => t.Title == prior.Title).ToArray() is [var exact]) return exact.Index;
        if (candidates is not [var only] || before.Count(SameRole) != 1) return null;
        // A unique language alone cannot distinguish commentary, accessibility
        // tracks or signs-only subtitles from the original dialogue.
        static bool Specialized(string title) => title.Contains("comment") || title.Contains("descript")
            || title.Contains("sign") || title.Contains("song") || title.Contains("sdh");
        return Specialized(prior.Title) || Specialized(only.Title) ? null : only.Index;
    }

    private IReadOnlyList<MediaStream> IndexedStreams(Guid id) => streams.GetMediaStreams(new MediaStreamQuery { ItemId = id });

    private static bool SidecarsIndexed(NativeVideo video, IReadOnlyList<MediaStream> indexed)
    {
        // RefreshSubtitles can request another probe. Do not treat an English
        // sidecar as missing while Jellyfin still lists the old links.
        var directory = Path.GetDirectoryName(video.TargetPath)!;
        var stem = Path.GetFileNameWithoutExtension(video.TargetPath);
        var files = NativeViewBuilder.Companions(video.TargetPath, directory, stem)
            .Select(link => link.Source).ToHashSet(StringComparer.Ordinal);
        return files.SetEquals(indexed.Where(s => s.IsExternal && s.Type is MediaStreamType.Audio or MediaStreamType.Subtitle)
            .Select(s => s.Path)) && files.All(File.Exists);
    }

    // Jellyfin can update the item's size and date before replacing its stream
    // rows. Require two stable observations before retiring a no-op handoff.
    // A later replacement can make the second observation without waiting
    // for the periodic check. Start the clock only after publication.
    private bool StableTrackLayout(string target, TrackChange change)
    {
        if (change.UnchangedSince is { } since) return DateTime.UtcNow >= since.AddMinutes(2);
        SaveTracks(target, change with { UnchangedSince = DateTime.UtcNow });
        return false;
    }

    private bool RememberTracks(NativeLayout layout, NativeSeason season, NativeVideo video, SourceCursor cursor,
        int provider, string staged)
    {
        var id = cursor.Episodes[video.TargetPath];
        try
        {
            if (!LoadTrackChanges() || library.GetItemById(id) is not Episode episode || episode.PrimaryVersionId.HasValue)
                return false;
            foreach (var (target, prior) in pendingTracks)
            {
                if ((target != video.TargetPath && prior.Original != id) || prior.Staged == staged) continue;
                // Never snapshot the old stream numbers for a second handoff
                // before the first has been applied. An abandoned stage is safe
                // to forget if the original file is still in place.
                if (File.Exists(prior.Staged)) return false;
                if (prior.HasSelections && MatchesStage(new FileInfo(video.SourcePath), prior))
                {
                    if (target != video.TargetPath || id != prior.Original || episode.Size != prior.Bytes) return false;
                    var indexed = IndexedStreams(id);
                    if (!SidecarsIndexed(video, indexed) || !Tracks(indexed).SequenceEqual(prior.Before)
                        || !StableTrackLayout(target, prior)) return false;
                }
                ForgetTracks(target);
            }
            var destination = TrackDestination(video.TargetPath, staged);
            var choices = new List<Choice>();
            bool history = false, resume = false;
            foreach (var viewer in users.GetUsers())
            {
                if (userData.GetUserData(viewer, episode) is not { } prior) continue;
                var audio = viewer.RememberAudioSelections ? prior.AudioStreamIndex : null;
                var subs = viewer.RememberSubtitleSelections ? prior.SubtitleStreamIndex : null;
                var progress = Capture(prior);
                var hasHistory = HasHistory(progress);
                if (!hasHistory && !audio.HasValue && !subs.HasValue) continue;
                history |= hasHistory;
                resume |= progress.PlaybackPositionTicks > 0;
                // A previous container switch may have left playback attached
                // by episode number with an empty row for this specific ID.
                var attachedOnly = hasHistory && userData.GetUserDataBatch([episode], viewer)
                    .TryGetValue(id, out var saved) && !HasHistory(Capture(saved));
                choices.Add(new(viewer.Id, audio, subs, Fingerprint(progress), attachedOnly));
            }
            var file = new FileInfo(staged);
            var selections = choices.Any(c => c.Audio.HasValue || c.Subtitle.HasValue);
            Track[] before = selections ? Tracks(IndexedStreams(id)) : [];
            if (selections && before.Length == 0) return false;
            var sample = TrackSample(file);
            // A different byte sample alone cannot prove Jellyfin refreshed
            // its index. Exclude both the old file and the previous index.
            var original = new FileInfo(video.SourcePath);
            if (new FileInfo(video.TargetPath).LinkTarget != video.SourcePath
                || !ReadableGroupedFile(video.TargetPath, original.Length)) return false;
            var distinct = (original.Length != file.Length || DifferentTime(original.LastWriteTimeUtc, file.LastWriteTimeUtc))
                && episode.Size is > 0 && (episode.Size != file.Length
                    || (episode.DateModified != default && DifferentTime(episode.DateModified, file.LastWriteTimeUtc)));
            SaveTracks(destination, new(layout.SeriesPath, layout.FranchiseId, season.AniListId, provider, video.Number,
                cursor.Revision, id, video.TargetPath, staged, file.Length, file.LastWriteTimeUtc,
                sample, DateTime.UtcNow.AddHours(24), before, choices.ToArray(),
                Baseline: new(history, resume, distinct)));
            return true;
        }
        catch (Exception error)
        {
            log.LogWarning(error, "Could not preserve track selections. Deferring the replacement.");
            return false;
        }
    }

    private void RestoreTracks(NativeRegistration group, SourceCursor cursor, SyncPass pass)
    {
        if (pendingTracks.Count == 0) return;
        var layout = group.Layout;
        foreach (var (target, change) in pendingTracks)
        {
            if (DateTime.UtcNow >= change.Until || change.Series != layout.SeriesPath || change.Franchise != layout.FranchiseId
                || !cursor.Episodes.TryGetValue(target, out var id)) continue;
            try
            {
                if (File.Exists(change.Staged) || ScanRunning() || PlayingSeries(layout)) continue;
                var slots = from season in layout.Seasons
                            from video in season.Videos
                            where season.AniListId == change.Release && video.TargetPath == target && video.Number == change.Number
                            select (season, video);
                if (slots.ToArray() is not [var slot]
                    || !TrackIdentity(cursor, target, id, change)
                    || Path.GetDirectoryName(change.Staged) != Path.GetDirectoryName(slot.video.SourcePath)
                    || group.Guide!.Releases.Single(r => r.AniListId == slot.season.AniListId).SourceProviderId != change.Provider
                    || !ConfirmedEpisode(layout, slot.season, slot.video, cursor, change.Provider)
                    || library.GetItemById(id) is not Episode episode || episode.PrimaryVersionId.HasValue
                    || new FileInfo(target).LinkTarget != slot.video.SourcePath
                    || new FileInfo(slot.video.SourcePath) is not { Exists: true, LinkTarget: null } source) continue;
                if (!MatchesStage(source, change))
                {
                    ForgetTracks(target); // Cancelled or superseded before indexing.
                    continue;
                }
                if (episode.Size != change.Bytes || episode.DateModified == default
                    || DifferentTime(episode.DateModified, change.Modified)) continue;

                // Only a remembered selection depends on the stream list. A
                // progress-only check also works for a silent episode.
                Track[] after = [];
                if (change.HasSelections)
                {
                    var indexed = IndexedStreams(id);
                    if (!SidecarsIndexed(slot.video, indexed)) continue;
                    after = Tracks(indexed);
                    if (after.Length == 0) continue;
                }
                bool unchanged = change.HasSelections && id == change.Original && after.SequenceEqual(change.Before);
                if (unchanged && !StableTrackLayout(target, change)) continue;
                var updated = false;
                foreach (var choice in change.Viewers)
                {
                    if (unchanged || (!choice.Audio.HasValue && !choice.Subtitle.HasValue)) continue;
                    if (users.GetUserById(choice.UserId) is not { } viewer
                        || library.GetItemById(id) is not Episode current || current.Path != target
                        || userData.GetUserData(viewer, current) is not { } fresh
                        || Fingerprint(Capture(fresh)) != choice.Progress) continue;
                    bool Unchanged(int? prior, int? value) => prior.HasValue &&
                        (value == prior || (id != change.Original && value is null));
                    var audio = fresh.AudioStreamIndex;
                    var subs = fresh.SubtitleStreamIndex;
                    if (viewer.RememberAudioSelections && Unchanged(choice.Audio, audio))
                        audio = Resolve(choice.Audio, MediaStreamType.Audio, change.Before, after);
                    if (viewer.RememberSubtitleSelections && Unchanged(choice.Subtitle, subs))
                        subs = Resolve(choice.Subtitle, MediaStreamType.Subtitle, change.Before, after);
                    if (fresh.AudioStreamIndex == audio && fresh.SubtitleStreamIndex == subs) continue;
                    if (PlayingSeries(layout) || ScanRunning()) return;
                    fresh.AudioStreamIndex = audio;
                    fresh.SubtitleStreamIndex = subs;
                    userData.SaveUserData(viewer, current, fresh, UserDataSaveReason.Import, CancellationToken.None);
                    updated = true;
                }
                if (PlayingSeries(layout) || ScanRunning()) return;
                var result = CheckPlayback(group, slot.season, episode, change, after);
                if (new FileInfo(target).LinkTarget != slot.video.SourcePath
                    || !MatchesStage(new FileInfo(slot.video.SourcePath), change)
                    || TrackSample(new FileInfo(target)) != change.Sample) continue;
                ForgetTracks(target);
                if (result is not null) pass.Replacements.Add(result);
                if (updated) pass.Record(group.Guide!, SyncAction.Tracks);
            }
            catch (Exception error)
            {
                log.LogWarning(error, "Could not restore a replacement track selection. Will retry after indexing.");
            }
            finally
            {
                if (pendingTracks.ContainsKey(target))
                {
                    var playing = PlayingSeries(layout);
                    if (playing) pass.PlaybackWork.TryAdd(layout.FranchiseId, "Audio and subtitle settings");
                    pass.Waiting[(layout.FranchiseId, playing ? SyncProblem.Playback : SyncProblem.Tracks)] = group.Guide!.Title;
                }
            }
        }
    }
}
