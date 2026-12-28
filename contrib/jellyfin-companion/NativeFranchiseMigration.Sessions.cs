namespace Jellyfin.Plugin.RyokanCompanion;

public sealed partial class NativeFranchiseMigration
{
    // Paused sessions can resume and seek into the same file. Check both the
    // original and the grouped view, even if a scan just dropped the index row.
    private IEnumerable<(Guid Id, string? Path)> PlayingItems()
    {
        foreach (var session in sessions.Sessions)
        {
            if (session.NowPlayingItem is not { } item) continue;
            yield return (item.Id, library.GetItemById(item.Id)?.Path ?? item.Path);
        }
    }

    private bool PlayingSeries(NativeLayout layout) => PlayingItems().Any(item =>
        item.Path == layout.SeriesPath || NativeViewBuilder.IsBelow(item.Path, layout.SeriesPath)
        || layout.Seasons.Any(season => NativeViewBuilder.IsBelow(item.Path, season.SourceFolder)
            || season.Videos.Any(v => v.SourceId == item.Id))
        || (string.IsNullOrEmpty(item.Path) && Cursors().GetValueOrDefault(layout.SeriesPath)?.Episodes.ContainsValue(item.Id) == true));

    // A playback wait leaves the journal in place. It isn't a failed scan
    // and must not put a group on the failed activation cooldown.
    private sealed class PlaybackWait(NativeLayout layout) : Exception("Waiting for playback to finish.")
    {
        internal NativeLayout Layout => layout;
    }

    private void CheckPlayback(NativeLayout layout)
    {
        if (PlayingSeries(layout)) throw new PlaybackWait(layout);
    }

    private void CheckPlayback(SourceChange change)
    {
        CheckPlayback(change.Before.Layout);
        if (sessions.Sessions.Any(s => s.NowPlayingItem is { } item
            && (change.Stable.ContainsValue(item.Id)
                || change.ChangedTargets?.Values.Any(v => v.PreviousId == item.Id) == true)))
            throw new PlaybackWait(change.Before.Layout);
    }

    private void CheckPlayback(IEnumerable<FranchiseChange> changes)
    {
        foreach (var change in changes)
        {
            CheckPlayback(change.Next.Layout);
            if (change.Previous is { } previous) CheckPlayback(previous.Layout);
        }
    }
}
