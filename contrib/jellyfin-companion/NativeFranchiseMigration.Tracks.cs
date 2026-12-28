using System.Collections.Concurrent;
using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Controller.Persistence;
using MediaBrowser.Model.Dto;
using MediaBrowser.Model.Entities;
using Microsoft.Extensions.Logging;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    // Keep only transient observations across a confirmed Ryokan handoff.
    // Readiness never edits the library or playback data. The operation lock
    // serializes these snapshots with the regular post-indexing check.
    private sealed record Choice(Guid UserId, int? Audio, int? Subtitle, UpdateUserItemDataDto Progress);
    private sealed record TrackChange(string Series, int Provider, int Number, Guid Original, long? OldSize, DateTime OldModified,
        string Staged, long Bytes, DateTime Modified, DateTime Until, Track[] Before, Choice[] Viewers);
    private readonly ConcurrentDictionary<string, TrackChange> pendingTracks = new(StringComparer.Ordinal);

    internal bool AwaitingTracks(string path) => pendingTracks.ContainsKey(path);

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

    private void RememberTracks(NativeLayout layout, NativeVideo video, Guid id, int provider, string staged)
    {
        var target = Path.ChangeExtension(video.TargetPath, Path.GetExtension(staged[..^".ryokan-new".Length]));
        pendingTracks.TryRemove(target, out _);
        try
        {
            if (library.GetItemById(id) is not Episode episode || episode.PrimaryVersionId.HasValue) return;
            var choices = new List<Choice>();
            foreach (var viewer in users.GetUsers())
            {
                if (userData.GetUserData(viewer, episode) is not { } prior) continue;
                var audio = viewer.RememberAudioSelections ? prior.AudioStreamIndex : null;
                var subs = viewer.RememberSubtitleSelections ? prior.SubtitleStreamIndex : null;
                if (audio.HasValue || subs.HasValue)
                    choices.Add(new(viewer.Id, audio, subs, Capture(prior)));
            }
            if (choices.Count == 0) return;
            var file = new FileInfo(staged);
            var before = Tracks(IndexedStreams(id));
            if (before.Length == 0) return;
            pendingTracks[target] = new(layout.SeriesPath, provider, video.Number, id, episode.Size, episode.DateModified,
                staged, file.Length, file.LastWriteTimeUtc, DateTime.UtcNow.AddHours(24), before, choices.ToArray());
        }
        catch (Exception error)
        {
            log.LogWarning(error, "Could not read the previous track selections for this replacement");
        }
    }

    private void RestoreTracks(NativeRegistration group, SourceCursor cursor)
    {
        if (pendingTracks.IsEmpty) return;
        var layout = group.Layout;
        foreach (var (target, change) in pendingTracks)
        {
            if (DateTime.UtcNow > change.Until) { pendingTracks.TryRemove(target, out _); continue; }
            if (change.Series != layout.SeriesPath || !cursor.Episodes.TryGetValue(target, out var id)
                || File.Exists(change.Staged) || ScanRunning() || PlayingSeries(layout)) continue;
            try
            {
                var slots = from season in layout.Seasons
                            from video in season.Videos
                            where video.TargetPath == target && video.Number == change.Number
                            select (season, video);
                if (slots.ToArray() is not [var slot]
                    || group.Guide!.Releases.Single(r => r.AniListId == slot.season.AniListId).SourceProviderId != change.Provider
                    || !ConfirmedEpisode(layout, slot.season, slot.video, cursor, change.Provider)
                    || library.GetItemById(id) is not Episode episode || episode.PrimaryVersionId.HasValue
                    || new FileInfo(target).LinkTarget != slot.video.SourcePath
                    || new FileInfo(slot.video.SourcePath) is not { Exists: true, LinkTarget: null } source
                    || source.Length != change.Bytes || source.LastWriteTimeUtc != change.Modified
                    || episode.Size != change.Bytes) continue;

                // Both sides use Jellyfin's indexed language codes. FFprobe
                // can report a different spelling (e.g. ger instead of deu).
                var indexed = IndexedStreams(id);
                if (!SidecarsIndexed(slot.video, indexed)) continue;
                var after = Tracks(indexed);
                if (after.Length == 0) continue;
                if (id == change.Original && after.SequenceEqual(change.Before))
                {
                    if (episode.Size != change.OldSize || episode.DateModified != change.OldModified)
                        pendingTracks.TryRemove(target, out _);
                    continue;
                }
                foreach (var choice in change.Viewers)
                {
                    if (users.GetUserById(choice.UserId) is not { } viewer
                        || library.GetItemById(id) is not Episode current || current.Path != target
                        || userData.GetUserData(viewer, current) is not { } fresh
                        || !EqualProgress(Capture(fresh), choice.Progress)) continue;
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
                }
                pendingTracks.TryRemove(target, out _);
            }
            catch (Exception error)
            {
                log.LogWarning(error, "Could not restore a replacement track selection. Will retry after indexing.");
            }
        }
    }
}
