using MediaBrowser.Controller.Entities.TV;
using MediaBrowser.Model.Entities;

namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    private static bool DifferentTime(DateTime indexed, DateTime modified) =>
        (indexed - modified).Duration() > TimeSpan.FromSeconds(1);

    private static bool ReadableGroupedFile(string target, long expected)
    {
        using var stream = File.OpenRead(target);
        return stream.CanSeek && stream.Length == expected && stream.ReadByte() >= 0;
    }

    // One result per category. If viewers differ, report the least certain
    // outcome, without exposing who watched, language preferences or offsets.
    private enum Evidence { None, Kept, Profile, Changed }

    private ReplacementCheck? CheckPlayback(NativeRegistration group, NativeSeason season,
        Episode episode, TrackChange change, Track[] after)
    {
        if (change.Baseline is not { } baseline || (!baseline.Distinct && episode.Id == change.Original))
            return null;

        var history = baseline.History ? Evidence.Kept : Evidence.None;
        var resume = baseline.Resume ? Evidence.Kept : Evidence.None;
        var audio = Evidence.None;
        var subtitles = Evidence.None;

        foreach (var choice in change.Viewers)
        {
            // Read back both the saved data and the view Jellyfin supplies to
            // the player. A later viewer edit is never rolled back to pass a check.
            var viewer = users.GetUserById(choice.UserId);
            var current = viewer is null ? null : userData.GetUserData(viewer, episode);
            var stored = viewer is null ? null : userData.GetUserDataBatch([episode], viewer).GetValueOrDefault(episode.Id);
            // After a container transfer Jellyfin can attach progress by show
            // and number while the new ID has no history. This is the same
            // case as ConfirmAttachedProgress. Never ignore a conflicting row.
            bool attachedOnly = (episode.Id != change.Original || choice.AttachedOnly) && !HasHistory(Capture(stored));
            if (current is null || stored is null || Fingerprint(Capture(current)) != choice.Progress
                || (!attachedOnly && Fingerprint(Capture(stored)) != choice.Progress))
            {
                if (baseline.History) history = Evidence.Changed;
                if (baseline.Resume) resume = Evidence.Changed;
            }

            Evidence Check(Evidence prior, MediaStreamType kind, int? selected, bool enabled, int? live, int? saved)
            {
                if (selected is null || prior == Evidence.Changed) return prior;
                if (!enabled || current is null || stored is null || live != saved) return Evidence.Changed;
                var expected = Resolve(selected, kind, change.Before, after);
                if (live != expected) return Evidence.Changed;
                return expected is null || prior == Evidence.Profile ? Evidence.Profile : Evidence.Kept;
            }

            audio = Check(audio, MediaStreamType.Audio, choice.Audio, viewer?.RememberAudioSelections == true,
                current?.AudioStreamIndex, stored?.AudioStreamIndex);
            subtitles = Check(subtitles, MediaStreamType.Subtitle, choice.Subtitle, viewer?.RememberSubtitleSelections == true,
                current?.SubtitleStreamIndex, stored?.SubtitleStreamIndex);
        }

        return new(group.CorrectedTitle ?? group.Guide!.Title, season.Number, change.Number, episode.Id == change.Original,
            history.ToString(), resume.ToString(), audio.ToString(), subtitles.ToString(), DateTimeOffset.UtcNow);
    }
}
