# Wanted

The Wanted page lists what the library is still after, the way Sonarr's Wanted page does. It lives at `/wanted` in the top nav next to Calendar.

## Missing

Every monitored episode that has already aired and is not on disk or downloading, grouped by series. A series whose monitoring is off does not appear, and neither do episodes that have not aired yet. When a Calendar timestamp is available for an episode, Wanted uses that timestamp to determine if it has aired. Each row links to the series page and shows the episode numbers it is short of. For episodes eligible for automatic recovery, Wanted shows the last check result and when another check can start. A retry time is the earliest eligible time. A busy pass can check the episode later.

With **Monitor all**, an episode can appear here before the provider announces a season total. Ryokan uses confirmed calendar airings and respects individual episode switches. A gap in the published schedule does not create missing episodes. The Library shows **air dates pending** for later episodes beyond the published schedule of an ongoing release.

When a finished season has several gaps, Ryokan looks for a complete pack and selects only the missing episodes. If the client times out while fetching the file list, Ryokan tries another verified pack or retries the original once before looking for individual episodes. It remembers timed-out sources for the rest of that search. Existing client selections stay intact, and every file still has to meet your import requirements.

## Upgrade targets

The tab is **Below good enough target** in requirements mode and **Quality cutoff unmet** in advanced mode. It lists every episode on disk that is below the selected upgrade target (Settings → Quality & Releases), for series that allow upgrades. In Minimum + good enough mode, actual resolution and selectable subtitle languages determine this status. In advanced mode, the existing source and resolution cutoff applies. Each entry shows the quality of the file you have. This is the same list the daily upgrade search works through.

If an upgrade pack already has a job in the download client, Ryokan preserves that job’s file selection and tries the next eligible pack. The scan skips the same pack for the rest of that release. If no alternative qualifies, Wanted explains the hold. The next upgrade scan can reconsider the pack.

If the client cannot confirm which files it selected for a new job, Ryokan holds the affected episodes for the rest of the scan. Each replacement still has to pass your configured audio, subtitle and quality checks before import.

## Searching

Each row has the same pair of buttons the series page offers for an episode. **Auto search** runs the series' automatic search and grabs the best release for every listed episode. **Interactive** opens the release list so you can pick one yourself.

The **Search for** menu at the top of that window decides what is listed:

- **Batch releases** looks for season packs and complete releases. Grabbing one opens the file picker with only the files for the episodes you are missing ticked, so a twelve-episode pack for two missing episodes downloads two files. Tick more if you want the rest. Each file shows the episode its name parses to. Picking a single episode from the menu and grabbing a batch from its results ticks that episode's file only. With the file picker turned off in Settings, a batch from this page is grabbed whole, as it is from the series page. Closing the picker without confirming still grabs the files that were ticked, a couple of minutes later; with nothing ticked, the grab is cancelled instead. The picker is for torrents. A Usenet batch has no per-file selection and downloads whole.
- **Episodes 3-11** (the whole wanted range, the default when more than one episode is wanted) runs one search and lists every single-episode release for those episodes, with an Episode column and the list ordered by episode. Batches are left out of this list on purpose, so a season pack only shows up when you ask for one. The first twelve wanted episodes each get their own query; past that only the series-wide search runs, so a series missing hundreds of episodes is a batch case. The per-episode entries stay the thorough option for one gap.
- **Episode N** searches that one episode, as on the series page.

Press **Grab** on the release you want. A queued episode moves to **Awaiting import**. This section shows the last client or import status and the next expected import check. An episode that needs a source-identity decision links to Review. Search actions apply only to the episodes still listed for search.

Tick several rows and press **Search selected**, or press **Search all** for every row on the current tab. Both run the automatic search. The searches run one series at a time in the background, and the toast in the corner follows along and reports how many releases were grabbed at the end. Only one such run goes at a time; a second request while one is running is refused rather than queued.

Automatic recovery keeps checking aired, monitored gaps when enabled under **Settings → General**. A first hold uses the usual interval. Repeated holds delay the next check by 30 minutes, then double the delay up to eight hours. During the first 24 hours after airing, the delay is capped at one hour and a different hold reason starts a new streak.

For older gaps, consecutive searches that find no eligible release count together. For example, an empty search followed by a search that found only unverified titles counts as two holds. Wanted shows the latest reason and the earliest retry time. If Ryokan cannot verify a pack's numbering, it keeps looking for another source. A title alias alone cannot establish which file belongs to each episode.

Recent episodes get priority, with one turn in four reserved for older gaps across passes. RSS and searches you start from Wanted can still find a release during the delay.
