# Ryokan Companion for Jellyfin

The companion presents a franchise as one series in your Jellyfin **Anime** library. Each release with media appears as a named season. A film appears as a season with one playable item. The watch guide labels TV series, films, OVAs, and specials and keeps optional branches separate from the main route.

Jellyfin scans a folder of symbolic links to the original media and reads local metadata for the series and its seasons. Jellyfin clients browse a standard series. Jellyfin Web also shows the watch guide next to the native season list. [Shoko virtual file system](https://docs.shokoanime.com/jellyfin/concepts/virtual-file-system)

## Install from Jellyfin

Library-wide grouping requires a Ryokan build that exports the franchise catalog and Companion 0.3.0 or later. Scoped previews and playback recovery require Companion 0.3.1. The companion was tested with Jellyfin 12.4.0.
1. Open **Dashboard → Plugins → Repositories**.
2. Add **Ryokan OVA** with this repository URL.

   ```text
   https://raw.githubusercontent.com/MajorSchloch/Ryokan-OVA/jellyfin-plugins/manifest.json
   ```

3. Open **Catalog** and install or update **Ryokan Companion**. Restart Jellyfin.

[Plugin releases](https://github.com/MajorSchloch/Ryokan-OVA/releases?q=jellyfin-companion)

## Group the Anime library

1. Use Ryokan's shared Jellyfin compatibility view as a location in the **Anime** Shows library. Ryokan writes `.ryokan-franchises.json` there after setup, imports, or metadata refreshes. For a Shows library with another name, set `LibraryName` in the companion configuration. [Compatibility view setup](../../docs/franchise-folders.md)
2. Run **Prepare Ryokan anime library groups** under **Dashboard → Scheduled Tasks**. Review `native-franchise/preview/plan.json` in the companion data directory. The preview lists eligible groups and the releases that need review.
3. Back up the Jellyfin configuration and database. Stop playback in the titles that will move.
4. Run **Activate Ryokan anime library groups**, then open a franchise under **Anime → Shows**.

Jellyfin shows one series for each verified franchise with two or more available releases. Movies, OVAs, and specials have their format in the named season. Jellyfin Web also shows Ryokan's watch guide beside the season list.

Starting with Companion 0.11, a single numbered TV or online season can also appear under its saved franchise name. Update Ryokan as well so it publishes franchises with just one tracked release. Companion requires a matching parent title, explicit season number, provider ID and source folder. For example, if you have only **An Adventure Season 2**, Jellyfin shows **An Adventure** with season 2 inside. No empty season 1 appears. When you add the first season later, it can take the vacant slot without changing the existing IDs. Side stories and standalone movies still need their own verified grouping.

The initial season order uses the first-watch route or a verified watch sequence when available. Otherwise, it follows Ryokan's storyline sections and premiere order. A later import gets the next free season number. When Ryokan publishes a reviewed first-watch order, the standard Jellyfin season shelf displays each release at its guide position. For example, a late import of *Legend of Crimson* appears after KONOSUBA Season 2 and before Megumin’s prequel. Clients that sort seasons locally by number still show the assigned numbers.

Activation verifies the original media paths, scans the new links, and transfers watched status, resume positions, play counts, last-played dates, and favourites. The original files and their external audio and subtitle tracks play through links. Jellyfin uses new item IDs for newly grouped items and keeps the IDs of active grouped items when episodes or releases are added.

If a refresh replaces the current scan, activation waits for a new scan to finish. If activation fails after it records playback data, Companion restores the original view and checks the saved data against its original items. If recovery is incomplete, run **Activate Ryokan anime library groups** again to resume recovery. Start a new preview after recovery finishes.

For a batch, set `PreviewFranchiseIds` in the Companion configuration to the IDs from `.ryokan-franchises.json`. Run Prepare again after each change to this setting. An empty list previews the full catalog. Activate applies the prepared scope, with the same checks for every franchise.

If a franchise gains episodes during activation, Companion completes the other verified groups and prepares one fresh preview for the affected franchise. The retry requires the same releases and existing episode mappings.

The first batch may take time because Jellyfin processes the media at its new paths.

## Automatic updates

Starting with 0.16.4, Companion checks an enrolled library when Jellyfin indexes an incoming episode or Ryokan publishes a new catalog. Ryokan can report individual imported files to Jellyfin. Even if the guide stays the same, new episodes, releases and specials can join their franchise. Companion combines repeated notifications. It also checks at startup, after library scans and every 15 minutes in case a notification was missed. New franchises use the same eligibility checks as a manual preview.

Companion waits while someone plays the affected franchise and checks again when playback stops. Adding episodes keeps the item IDs of previously grouped episodes. If storage drops out, Jellyfin may temporarily hide an unavailable episode. Companion keeps the registration unless Ryokan confirms a removal. Once files and links are back, Companion checks the saved episode IDs and requests a scan for missing items. Repeated scans for the same incomplete inventory back off from 15 minutes to eight hours. A canceled scan with no successor allows automatic rollback and retry.

Starting in 0.18.5, Companion also checks the modification times of up to 256 registered video folders every 12 seconds while idle. When a file is replaced at the same path, Companion verifies its grouped link and episode identity before asking Jellyfin to refresh that item. Playback, scans and Jellyfin’s indexing queue can delay the refresh. In-place writes and filesystems with unreliable timestamps still rely on the regular inventory check.

In 0.18.18, a folder change can trigger a check of just the affected franchises once the library is caught up. Companion verifies their source files, links and indexed episode IDs first. A changed mapping, a pending track restore or an overdue audit triggers the usual full check. A folder check leaves the last full check time and the next scheduled check unchanged.

If you use Tdarr, the [optional Linux publishing step](tdarr/README.md) keeps the original path readable while a verified encode is copied from the cache. Install it separately in the transcoding flow. Companion alone cannot keep a path available if another program removes the old file before publishing its replacement.

For replacements at the same path, Companion checks the size and modification time against the indexed episode during its periodic episode checks. It asks Jellyfin to refresh the verified grouped path if the size differs or the file is newer by more than one second. A replacement that preserves both values can escape detection. Jellyfin handles the refresh asynchronously.

Uncertain mappings appear in the Jellyfin log and in the plugin’s `native-franchise/automatic-review.json`. If incoming and grouped items already have different playback histories, Companion keeps both records and reports the affected group in **Needs attention**. A rollback does not immediately retry that conflict. Other groups can continue.

Automatic updates start after the first successful library activation. Set `EnableAutomaticUpdates` to `false` to pause them. For a limited rollout, set `AutomaticFranchiseIds` to the catalog IDs to update. An empty list covers the enrolled library. An outstanding manual preview or a nonempty `PreviewFranchiseIds` reserves the library for the operator.

### Franchise metadata and artwork

Starting with 0.16.0, Companion uses the **main release selected by Ryokan** for the grouped series, even when a prequel comes first in watch order. The franchise keeps its name and Jellyfin identity. Companion reads the main release's local provider ID, original title, synopsis, year, rating and genres. It looks for a local poster and backdrop and can reuse the original season cover without its format label.

With 0.16.1, Ryokan can publish an ordered list of eligible releases in `metadataReleaseIds`. Companion uses the first one with an indexed season and matching local provider identity. For example, a group created from a recap can use Season 2 until Season 1 arrives. An empty list leaves the group alone. Older catalogs still use the owner. Switching sources requires matching evidence for the previously generated details and the new release. Ownership, watch order and season slots stay unchanged.

Automatic updates also check existing groups. Companion can repair a legacy automatic match when the catalog, registered folder, main release NFO and indexed season agree. It waits during playback. No episode or playback records need to move.

Starting with 0.16.3, Companion checks the original title, synopsis, year, rating and genres separately. It compares Jellyfin and the grouped `tvshow.nfo` with the last values it wrote. A custom name or an extra genre can stay in place while other details update. Companion respects series and field locks, carries local genres forward and remembers genre removals. When a different release becomes the main source, a missing score clears the previous release’s generated score. The source files stay untouched.

In Companion settings, **Local metadata kept** lists preserved changes and locks. No action is needed for those fields. **Needs attention** identifies a conflicting provider ID or a field edited differently in Jellyfin and the grouped NFO. A conflict over one field leaves both versions intact while unrelated fields can update. Once the values agree, the next automatic check clears the warning. If Companion cannot verify a previous source, it leaves the metadata alone and checks again later.

Jellyfin stores uploaded and downloaded artwork together. Companion fills empty image slots and keeps existing images, including custom uploads. To change an existing poster, use **Edit images** on that series in Jellyfin.

From 0.18.14, an empty backdrop can also come from another verified, non-optional release on the main route, in Ryokan’s metadata order. This does not change the main release, poster or watch order. Companion can rebuild its cached season posters and fill an empty grouped episode thumbnail from one matching local image (for example, `Episode 01-thumb.jpg`). Multiple candidates, missing uploads and locked items are left alone. These checks use the existing automatic updates and require no full library refresh.

When publishing a Jellyfin view, Ryokan lets Jellyfin discover the local `backdrop.jpg` directly. Its metadata check removes redundant relative fanart references from matching generated series NFOs where the image is present. Other metadata and the images themselves stay in place.

### Late episode titles

With Companion 0.14.0 and the matching Ryokan update, leave automatic updates enabled. Ryokan checks cached titles at startup and after its regular 12-hour metadata refresh. Episodes aired in the past 14 days with missing titles can get another provider check after 12 hours. Older episodes catch up as provider data becomes available.

Ryokan updates its own unedited `Episode N` metadata files in libraries configured for the Jellyfin view. Companion applies each verified name to the existing Jellyfin episode on its next check. This works for standalone and grouped releases without replacing artwork or video, and preserves watched status and resume points. A restricted franchise list limits this to the enrolled groups in that list. Companion leaves locked names, existing descriptive titles, movies, specials, multi-episode files and uncertain episode mappings alone.

### Check synchronization

Open **Dashboard → Plugins → Ryokan Companion → Settings** as a Jellyfin administrator. **Refresh status** reads the latest check without starting a scan. The sections appear when there is activity.

- **Needs attention** gives you a next step for each conflict. For example, check the provider IDs and folders if a release appears to have changed identity. An older catalog that supports additions alone also appears here.
- **Waiting to retry** identifies updates waiting for playback to end, track information, indexing or a temporary problem to clear. Companion checks again when playback stops, after a scan or every 15 minutes. Repeated failures can move to **Needs attention**. Playback and track waits stay automatic.
- **Replacement checks** shows the latest result. Expand it to see up to 12 recent checks of grouped episodes replaced through Ryokan. Each entry shows whether the episode kept its Jellyfin item or transferred to a new one, and what happened to playback history, resume points, audio and subtitles.
- **Automatic changes** lists the three most recent changes, including replacements, repaired episode positions, updated titles and adjusted track settings. Expand **Earlier changes** to see up to 12 entries in total. Companion groups similar changes to the same series during one check.

An incomplete check keeps earlier findings visible until a full check confirms they cleared. Results start fresh after a server restart or a change to the update scope. The report excludes viewer records, media paths and raw errors. The Jellyfin server log has technical details if you need them.

Starting with Companion 0.18.15, a replacement check reads the old grouped file before publication and matches samples of the new file to the staged copy after indexing. It compares saved viewer data, including watched status, play counts, dates and favorites. **None saved** means there was no previous value to compare. **Profile default** means at least one track could not be matched uniquely. **Unconfirmed** can mean someone changed playback or a selection during the update. The check never rewinds playback to make an older record match.

These checks sample files at two points. They cannot guarantee continuous streaming between those reads. Direct changes by other tools, such as a transcode outside the Ryokan handoff, lack a before snapshot. They do not generate a playback verification result.

### Changes during playback

Playing or pausing a video holds changes to its group. Other groups can still update independently. If a viewer starts watching during a scan, Companion checks again before switching links or moving viewing history. An interrupted update can keep a shared operation waiting until the last affected viewer stops. Companion then rechecks the library and resumes or safely retries the change.

This protection depends on Jellyfin reporting the session and Ryokan retaining the source during replacement. It cannot keep a file playable if another tool deletes or overwrites it directly.

### Franchise display names

With Companion 0.16.2, automatic updates can apply Ryokan’s curated display name to an existing native series and its cached season and episode labels. Companion checks the main release, its local provider identity and the old generated title. It recognizes a release name or a matching series prefix in the release and folder names. Custom names, locked items and separate storylines stay in place. The update keeps the same media paths, episode titles, item IDs and viewing history.

Starting with Companion 0.14.2, automatic updates can correct a franchise that inherited a prequel movie’s name. Ryokan checks that the saved name matches a direct movie prequel and that the name without the movie label matches a title of the main TV or online series. It keeps distinct local names and ambiguous matches unchanged.

Companion checks the registered series, provider and generated metadata before updating the parent title and its cached labels in Jellyfin. Locked titles and edited names stay in place. The original folder can still contain the movie label. Release titles, file paths, season numbers and watch order stay the same.

### Replacements and removals

Use Companion 0.11.3 or later with a Ryokan build that exports `retirementRevision` and `retirements`. Allow a scan with all sources online after updating both applications. Companion records the verified episode IDs and starts tracking future changes. Older catalogs still support additions. Earlier missing files stay on hold.

With Companion 0.18.0 and a matching Ryokan build, a grouped episode stays playable while its replacement is checked. Configure Ryokan’s Jellyfin server and API key, publish the shared view and enable automatic updates for the group. No new scheduled task or database migration is needed.

- **Same format** — For a single regular episode in the same source season, Ryokan checks the incoming file against your requirements and stages it beside the old video. Companion verifies that it can read the staged file and confirms the release, episode, current Jellyfin item, generated link, source metadata and inventory. Ryokan keeps the registered filename even if your naming template has changed. One filesystem rename switches the bytes under the existing link. Watched status, resume positions, favorites, play counts and dates stay on the same Jellyfin item.
- **Waiting** — Playback, a conflicting mapping, a busy server or an unconfirmed response keeps the original and the download in place. The automatic importer retries from the download. For manual imports, retry once the conflict clears. If a recycle bin is configured, Ryokan prepares a private backup and checks readiness again before switching. A failed final rename can leave a complete recovery copy alongside the unchanged original.
- **External tracks** — A video rename is atomic. Separate subtitle files switch individually. Companion reconciles generated subtitle links on its next idle pass and leaves custom files alone. A changed subtitle format may take a scan to appear.
- **Container changes** — A change such as MP4 to MKV also waits for readiness, then uses the existing replacement record and playback transfer. The grouped item may briefly be unavailable during indexing and direct links to the old ID can change. Companion verifies the new ID and each viewer’s playback data after the scan.
- **Removals** require a matching record of a successful removal in Ryokan. Removing a library entry while keeping its files leaves the native registration alone. A later release cannot take a retired release’s season number. A group that shrinks to one release keeps receiving episodes.
- **Holds** include ambiguous replacements, attached specials and incomplete source inventories. Companion keeps checking automatically. Ryokan retains up to 256 recent change records and exports the newest verified records that fit the catalog. A restore or path reuse invalidates the corresponding evidence.

Starting with 0.14.1, Companion checks the catalog when Ryokan publishes it and when a Jellyfin library scan starts. For a single episode renamed or replaced in the same source season with the same extension, Companion can switch the existing link before Jellyfin prunes it. It checks the registration, replacement record, provider, source episode metadata, file size and complete inventory. Each retained video or matching external track link switches by atomic rename. The grouped item keeps its path. After the scan, Companion verifies Jellyfin’s original episode index before committing the new registration. A restart can repeat this check.

For older installations, multi-episode files, different folders and changes outside the protected import flow, if the old file disappears before the new record is visible, the grouped link can be unavailable until Companion verifies its replacement. A scan that already removed the item needs a later pass to restore it. Missing metadata, active playback, unsupported layouts or storage without change notifications can delay the switch. Renaming a file outside Ryokan provides no replacement record. If another change supersedes the evidence before the index catches up, Companion needs fresh proof to finish. Conflicting evidence stays in **Needs attention** for review.

### Remembered audio and subtitle choices

Companion 0.18.1 uses Jellyfin's per-viewer **Remember audio selections** and **Remember subtitle selections** settings. For a grouped episode that goes through Ryokan's replacement check, Companion compares the old and new tracks after Jellyfin indexes the replacement. For example, Japanese audio can move from track 2 to track 1 while another viewer keeps English audio and subtitles off. Profile language preferences stay unchanged.

Companion matches each selection by language, track type, forced and hearing-impaired flags, and a distinct track title when necessary. If a match is missing or ambiguous, the affected choice falls back to Jellyfin's profile rules. A new viewer choice or playback change takes priority. A separate choice already on a returning item is left alone.

Starting with 0.18.2, Companion saves pending choices in its private data folder before confirming a replacement. A Jellyfin restart can interrupt the handoff. On startup, Companion checks the registered episode, replacement file and viewer state again before restoring any choices. It removes completed records and expires unfinished ones after 24 hours. If the track list looks unchanged, it waits for a second reading at least two minutes later to allow the index to catch up.

An open player can still see the previous tracks during indexing. Changes made outside Ryokan and external tracks Jellyfin cannot index may require choosing a track in the player again.

### Playback decisions in Ryokan

With Companion 0.13.0 and Ryokan’s Jellyfin connection configured, Ryokan checks for playback decisions once a minute using the existing server API key. Both components need the update. The **Review queue** and library badge show decisions for tracked releases. Indexing, playback, missing storage and unverifiable identities stay in Companion diagnostics. A playback choice can never authorize a different episode or bypass a missing replacement record.

When a previous format returns, Companion checks whether its old progress has changed since the last switch. It carries forward the current progress if the old copy is unchanged. It can also combine compatible records, retaining favourites, the higher play count and the latest play date.

If two histories disagree about watched status or resume position and neither can be identified as stale, choose **Keep current history** or **Use earlier history** in Ryokan. The choice applies only to conflicting viewer records for that episode or episode range. The worker verifies the exact change and both histories again before applying the answer. Changed evidence invalidates the choice. Neither option removes media files.

Only the Jellyfin server API key can exchange decisions. The queue receives the release, episode range, formats, conflict count and an opaque identifier. Individual viewer records stay in Jellyfin.

Companion only archives generated links and metadata under `native-franchise/maintenance-history`. It never moves the source media. It finishes or reverses interrupted view changes before applying another update. Back up the plugin data directory with the Jellyfin library so the registration, saved IDs and recovery records stay together.

## Use a single guide

For a library without the shared catalog, put a guide at `Jellyfin.Plugin.RyokanCompanion/franchise.json` in Jellyfin's plugin directory. Use **Prepare Ryokan native franchise** and **Activate Ryokan native franchise**. When you connect the library to Ryokan's catalog, the same native items use Ryokan's published watch route. [Monogatari guide](examples/monogatari.json)

## See how many episodes are left

Companion 0.18.8 shows episode availability on series and season pages in Jellyfin Web. The series count covers episodes on the main watch route in your library. Movies, optional stories and seasons outside your library stay out of the total. Open a season to see just its episodes. Both views include playable episodes you’ve already watched and show the next airing when Ryokan knows the date.

Jellyfin can store seasons 2 and 3 in slots 1 and 2 when you start a series partway through. Companion uses explicit season titles or a confirmed chain of numbered sequels for the season shelf, Web home cards and Web player. If the numbering is unclear, the player keeps Jellyfin’s numbering. Native apps may show the original slot numbers. The queue, files, item IDs and viewing history stay in place.

Bring up the video controls in the server-hosted Jellyfin Web player. Tap **7 left** to see how many episodes you can play, when the next episode airs and what follows this season in the watch order. On narrow screens the episode number stays ahead of long titles. Tap again, click outside or press Escape to close the panel. Playback continues.

Companion 0.18.11 shows where the series **Play All** queue goes after this season. For a single film with a follow-up, tap **Watch order**. The expanded guide and player flag a missing release, a confirmed upcoming episode or an optional detour. **Outside the guide** means the local queue continues beyond the suggested route. Only explicitly marked extras count as optional.

Companion extends a release-order guide when the catalog links lead to a single sequence that agrees with the local seasons. It keeps missing steps in place. A film with another edition can connect two seasons only when both neighbours point to that edition and the other edition is untracked. Curated guides keep their own order.

Starting with Companion 0.18.16, a **First watch** guide can continue into a new release before the curated list catches up. The full guide must already match the beginning of the season shelf. Each added release needs a unique direct sequel link and matching local files in catalog order. The combined guide is labeled **Watch sequence**. Optional branches stay separate. Jellyfin still skips absent unmonitored episodes and stops at monitored gaps.

With Companion 0.18.19 and the matching Ryokan update, **First watch** also uses complete editorial guides from Add Anime. A guide can put a movie between seasons, keep split seasons together and leave side stories out of Play All. A starting hint or a choice between editions never sets playback order. Existing episode IDs and season folders stay in place.

When a missing episode joins the library, **Next Up** can offer it to viewers who stopped at the gap. A viewer who already started a later episode keeps their resume point. Starting **Play All** again includes the new episode and stops at the next required gap. An open player may still have its earlier queue.

Expand **Watch order** or the episode counter to see why a release is unavailable. **Not added to Ryokan** means the release appears in the franchise but has no library entry. **Unmonitored** means monitoring is off for all its episodes. For monitored releases, Companion can show a future airing, a pending download or import, verification, or a review hold. A pending transfer never counts as playable.

For example, if a film between two seasons is unavailable, **Watch next** can wait for the film while **Play All** goes straight to the second season. The preview uses the episodes visible to your profile and omits uncertain transitions. It leaves your current playlist, progress and playback controls alone.

Companion 0.18.7 uses the matching Ryokan update for air dates. Times appear in your device’s time zone. If the schedule only lists a day, the panel shows that date without a time. The watch order follows the current release even during a rewatch. It lists accessible optional releases with a known place before the next main release. These suggestions never add anything to your queue.

Episode 5 of a 12-episode season might show **7 left · 2 available · 5 upcoming**. A file containing episodes 5 and 6 leaves six. The marks show your position within this release, including on a rewatch.

- **Left** counts every episode after the current file in this season. Other seasons, films and extras never increase the count.
- **Available** counts later playable episodes visible to your profile. If the season length is unknown, the player counts consecutive playable episodes and omits the total.
- **Upcoming** counts episodes with evidence that they have yet to air. A missing download alone never counts as upcoming. The numbers can differ when a file is missing, awaiting verification or has no confirmed air date. A gap can still stop autoplay even when later episodes are available.

For a confirmed single first season, the Web player shows **E05**. Adding another main season restores Jellyfin’s usual **S1:E5** label automatically, even before the sequel downloads. Adding a bonus movie leaves the short label in place. If the release identity or season is uncertain, Jellyfin keeps its usual title.

The player checks when an episode opens and refreshes during playback. Standalone shows require a current Ryokan availability file with the exact release folder and provider ID. Movies and single-part titles have no episode count. Native apps keep their own controls. These display changes leave metadata, playback order and viewing history intact.

## Follow the watch order

In Companion 0.5, open a franchise in Jellyfin Web. **Watch next** plays the first unwatched episode on its route. **Resume** continues your most recently started episode on that route at your saved position. The player queues the following unwatched episodes up to the next gap. Each viewer has a separate route through the same files.

In Companion 0.8.1, expand **Watch order** above the season list. **Order** shows the sequence and its source when available. **Up next** shows where to continue, including any gap that prevents playback. A required episode gap stops the queue and shows which episode is unavailable. If the catalog lacks an episode total, the queue stops at the end of that release's available files. Update Ryokan as well as Companion to receive episode totals and the latest routes.

In Companion 0.15, **Up next** names a missing release and explains whether it’s a prequel, movie, recap or another type. If the next available release starts at episode 1, **Open the next available release** takes you to its Jellyfin details. Opening the link leaves playback and watch history alone. A missing episode within a season still stops the route.

If you choose to watch that first episode, Companion can continue in the later release for your profile. Saved resume positions still take priority. A missing film stays unwatched and returns to the route when it arrives. Finishing the available episodes leaves a reminder about the gap.

The **Branches** tab appears when the guide has additional releases. Its **Optional branches** section contains bonus stories and alternate endings. An attached special can link to a catalog release through its own AniList ID or an exact parent, episode number and indexed title. Additional specials with unknown placement stay playable there. **Other storylines** lists the remaining releases.

Starting in Companion 0.10, **Up next** can show **Optional before continuing** between two releases. It appears when you finish the previous release and have yet to start the next one. Only available, unwatched extras that Ryokan explicitly places there in a reviewed order appear. Select one to open its details. **Watch next**, Next Up and autoplay stay on the main route. You can always find optional releases under **Branches**.

The season shelf and episode season labels use shorter names such as *Season 3*, *Legend of Crimson · Movie* and *Sunny Day · Optional special*. Season numbers come from the release titles. Jellyfin keeps the original metadata, item IDs, season slots and progress. The metadata editor and clients that read the stored titles directly still show the full names.

Companion 0.11.3 avoids repeating a format already in a release title. For example, an optional *Bridge Crossing OVA* appears as *Bridge Crossing OVA · Optional*. Existing season folders and stored titles stay in place.

Companion 0.11.2 expands the shorter titles from **Next Up** and **Continue Watching** to **Recently Added**. Whether Jellyfin groups new arrivals by series, season or episode, the card still opens the same item. For example, Jellyfin Web shows *KonoSuba* above *Legend of Crimson · Movie*.

Jellyfin Web hides the internal episode number on home cards for single-part movies, OVAs, specials and online releases when the guide and the indexed file agree and the episode title repeats the release name. Regular episodes, partial releases and distinct episode titles keep their numbers. Native clients receive the original season and episode numbers for playback and may display them, such as S5:E1.

The Web entry loader uses the bounded response capture from WatchGuard. The guide reads data with the current Jellyfin user's library access. [WatchGuard](https://github.com/MajorSchloch/jellyfin-plugin-watchguard)

### Use the same route on native TV clients

With automatic updates enabled, Companion 0.18.10 checks the watch guide, season shelf, **Next Up** and **Play All** after library changes. Open the Companion settings in Jellyfin to see how many groups passed the last check, are waiting or have conflicting metadata. The check uses the Jellyfin index and simulated viewing progress. Each viewer’s permissions, saved position and playable files are checked when they request playback.

Companion can restore a misplaced season number when the saved group, provider, metadata files and indexed episodes confirm one free slot. It respects locks and waits for playback and scans to finish. If Jellyfin still returns an old queue after a repair, Companion puts the visible episodes in their verified order. It leaves explicit sorts, item IDs, files and viewing history alone.

On an uncurated route, a movie outside the library can appear in the guide while Jellyfin offers the next local episode. Optional branches and unmonitored recaps can also differ. These cases need no action. A missing monitored episode inside a local season still stops automatic playback.

Starting with Companion 0.18.13, when a movie or season fills a known gap between two releases, the shelf, guide, player and **Play All** put it in sequence. Companion checks both neighbours against the earlier library and requires one clear chain covering all local releases. An ambiguous route keeps Jellyfin’s existing order.

If you finished the first season, **Next Up** offers the newly added movie. If you already watched the first episode of the following season, you can continue there. The movie stays unwatched and you can start it anytime. This also applies to a complete, untouched season that arrives late. Starting it creates a normal resume point. No files or season slots move.

Companion 0.18.9 also recognizes numbered TV and online seasons that arrived out of order. When season 4 arrives before seasons 2 and 3, the season shelf and **Play All** can still show seasons 1, 2, 3 and 4 in order. **Next Up** offers season 2 after you finish season 1. If you already started season 4, your resume point stays there.

This works without a curated guide when Ryokan's route, release order, season numbers, direct sequel links and registered sources agree. Mixed releases and ambiguous links keep their existing behavior. A reviewed watch order still takes priority. Companion leaves the stored season numbers and item IDs alone, so clients that sort locally by number can still show the original order.

With automatic updates enabled, Companion 0.18.2 checks grouped episode positions on startup, after library changes and during the periodic check. For example, a metadata refresh can send **Next Up** straight to the next season even though the missing step is still playable. Companion restores the indexed number when the saved item, release, link and both episode metadata files agree. It keeps the assigned season folders, custom titles and viewing history.

Playback and scans can delay a repair. Locked metadata, overlapping numbers and conflicting source information stay in Companion Health for another check. They don't create playback decisions in Ryokan. The **Review queue** is reserved for competing viewer histories that need a choice.

Companion 0.9 uses Ryokan's reviewed first-watch route when the series has a different physical season order or contains optional releases. **Next Up** on Home and the series page prefers your latest unfinished main episode, then the first unwatched one. For example, after KONOSUBA Season 2, the next item is *Legend of Crimson*, even if the film arrived after Season 3.

**Continue Watching** keeps the episodes you actually started, including optional films. **Next Up** follows the main route. An optional film stays available separately, and a newly available sequel can appear after you finish the previous season.

If a complete prequel appears at the start of the route after you watched episode 1 of the release it directly precedes, Companion keeps your place in the main story. A new viewer still starts with the prequel. **Play All** keeps the full route, and starting the prequel yourself gives it a real resume point. Jellyfin treats a full reset to unwatched like an untouched release, so open that prequel directly to restart it. Partial prequels, uncertain links and films between seasons keep their normal positions.

The same order applies when a client asks Jellyfin for a series queue starting at an episode, its adjacent episodes, or the standard Android TV **Play All** list. A missing required step stops the queue. Open a later episode to start there, or select a bonus directly to watch its own release. Skipped bonuses stay unwatched. These requests leave files, season numbers, item IDs and saved progress untouched.

On reviewed routes that Companion manages, **Next Up** follows your progress if you start a later release yourself. **Play All** from the beginning still stops at the gap.

### Missing episodes

With Companion 0.17 and a matching Ryokan update, **Watch order** shows which required episode is missing, pending download, awaiting verification, held for review or yet to air. Expand **Order** to see gaps by release. The guide checks again about once a minute while a gap is visible.

For grouped series, **Watch next**, **Next Up** and server-generated play queues stop at a missing monitored episode, including within a season that already follows Jellyfin’s order. A download finishing is only one step. Ryokan must import the file and Jellyfin must index a matching, accessible episode. An upgrade in progress leaves the current playable copy available. Start a later episode explicitly or resume it from your saved position if you want to continue past a gap. A stopped player stays stopped. The next queue request picks up newly available episodes.

An absent episode explicitly set to **Unmonitored** in Ryokan can be skipped. This works for recaps and other intentional omissions. A title containing “recap” never grants permission to skip. The check leaves ordinary browsing, shuffle, unrelated libraries and saved playback data alone. Apps that build their own queues or have already queued a later item may still skip a gap. For unreviewed release orders Jellyfin can still move between available seasons without inserting a missing movie. Use **Watch order** in Jellyfin Web to check the route.

Ryokan writes `.ryokan-availability.json` in its Jellyfin view during synchronization and about once a minute. Only the matching provider ID and release folder can supply monitoring choices. After five minutes without an update, Companion hides old transfer details and retains the last known monitoring choices. Without matching data, the Web guide keeps its existing gap checks and native series use their previous behavior.

Before downgrading Ryokan to a version that predates this file, stop Ryokan and move its availability file outside the managed view. Check for temporary files named `.ryokan-availability-` followed by 12 letters or digits from an interrupted write and set those aside too. Keep the catalog, state and media links in place.

### Move a single bonus to Special Features

Companion 0.6 can apply Ryokan's published watch route to an enrolled franchise. In the plugin configuration, add its catalog ID to `NativeWatchOrderFranchiseIds`. Keep automatic updates enabled. The default list is empty.

For Darker than Black, the route is the original series, the four Origins episodes, then Gemini. Jellyfin includes Origins in **Next Up** and **Play All**. **Beneath Cherry Blossoms** appears under **Special Features**. Each viewer controls autoplay in their Jellyfin client.

Companion checks the native season order and requires every episode on the main route. It can place an explicitly optional, single-episode OVA or special under **Special Features**. An incomplete season, a different season order, or an ambiguous branch produces a hold. The Web guide explains when to use **Watch next**. The administrator can find the reason in `native-franchise/automatic-review.json`.

Companion checks the route again after library scans. A change to the Ryokan route can return a bonus to its regular season. Removing the franchise ID from the setting also restores the regular season. The transfer preserves each viewer's watched status, resume position, play count, favorite and last-played date. If two copies have independent viewer changes, Companion keeps them for review.

## Release posters

Companion 0.8 adds a format label such as **TV**, **Movie** or **OVA** to each managed release poster with usable artwork. A reviewed guide can also mark a release **Optional**. The label is part of the season image that Jellyfin serves to its clients. The plugin keeps the original artwork and generates a separate image for display.

An attached special gets its own format and optional badge when its shelf contains a single file that matches one guide release. Shared or ambiguous shelves keep a neutral **Special** badge. A side story or movie is only marked optional when the guide says so.

Older groups can keep their original AniList key when Ryokan assigns a franchise key. Companion checks the owner, registered releases, source folders and season paths before using the updated guide for posters, season names and playback. This leaves paths, item IDs and viewing history in place. If ownership is unclear, Jellyfin keeps its native presentation.

Ryokan links to the guide it uses in the franchise’s Releases view. For example, KonoSuba places *Legend of Crimson* after Season 2 and Megumin’s prequel before Season 3. Evangelion keeps the TV series, theatrical ending and Rebuild films together. [KonoSuba guide](https://animeinorder.com/konosuba-watch-order#recommended) · [Evangelion guide](https://animeinorder.com/evangelion-watch-order#recommended)

## Independent storylines

Ryokan keeps the franchise and its follow in one place. On the Releases tab, a franchise with a named independent storyline has expandable sections. Each section shows how many releases have files. Premiere date still shows a flat list.

With Companion 0.7.0 and automatic updates enabled, an independent storyline gets its own native series in the Anime library. The initial definition is **Fate/Grand Order**. Its five main releases with media appear as named seasons. A new release with a verified connection to that storyline joins it on a later scan. Shared-universe links and similar titles alone do not assign a release. Alternate endings stay with their associated story.

When releases already belong to a grouped series, Companion verifies the new links and transfers each viewer’s watched status, play count, favorite, last-played date and resume position. It retains the previous generated season directories under its private data folder. A conflicting viewer record or changed source holds the change for review. The original media paths stay in place.

## Build and verify

Build the plugin with the .NET 10 SDK.

```sh
dotnet restore --locked-mode
dotnet build -c Release --no-restore
```

Run the tests with a disposable Jellyfin server and generated media.

```sh
python3 tests/verify.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/library.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll --legacy /path/to/0.2.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/native_tv.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/native_routes.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/sequel_order.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/late_releases.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/gap_recovery.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/episode_recovery.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/watch_audit.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/watch_gaps.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/episode_counter.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/maintenance.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/track_choices.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
dotnet build -c Release tests/scan-gate/ScanGate.csproj
python3 tests/recovery.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll --scan-gate tests/scan-gate/bin/Release/net10.0/ScanGate.dll
python3 tests/storylines.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/single_release.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/season_shelf.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/season_posters.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/franchise_metadata.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
python3 tests/artwork.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
```

The single-guide test accepts the 0.1.0 DLL with `--legacy` to rehearse removal of the old pilot collection. The library test uses 0.2.0 to verify the native pilot upgrade. It also replaces a scan during activation and cancels activation after Jellyfin removes the original items. Pass `--watchguard` with the WatchGuard DLL and `--playwright` with the installed Playwright package directory for the desktop, mobile and TV-layout checks in Jellyfin Web. The TV check opens and closes **Watch order**, then presses Down to reach a visible Jellyfin card. The browser tests also open the named season and start playback from the saved resume position.

Pass `--playwright` with the Playwright package directory to `tests/season_shelf.py` to test all three home rows in Jellyfin Web. The desktop test opens the movie from Next Up and resumes playback from Continue Watching. The narrow and TV layouts open the season from Recently Added.

Pass the same option to `tests/episode_counter.py` to check the counter while playing generated videos in Jellyfin Web.

Pass the same option to `tests/maintenance.py` for desktop and phone checks of the administrator settings page, including a temporary outage, a mapping conflict and a failed status request. The maintenance test also verifies two viewers’ progress across a replacement, an episode removal and restoration, and full franchise re-enrollment.

Pass `--catalog` with the published manifest to check that the plugin installer extracts the exact build.

The recovery test interrupts only its own disposable server. It checks repeat notifications, an offline import, a restart during activation, canceled scans, missing storage, same-path replacements, playback deferral and conflicting data. It compares episode IDs, watched status, resume positions, favorites, play counts and last-played dates for two viewers.

The Monogatari example uses the published first-watch route. The Koyomi Vamp compilation is an optional branch. The Darker than Black example places the Origins OVA between the two TV seasons. [Monogatari watch order](https://animeinorder.com/monogatari-watch-order#recommended) · [Koyomi Vamp](https://anilist.co/anime/181970) · [Darker than Black guide](examples/darker-than-black.json) · [Origins](https://anilist.co/anime/7338)
