# Retained source cleanup

## Original downloads after Tdarr

Ryokan can recheck retained download copies after Tdarr replaces a library video. In **Downloads → Sources & cleanup → Original downloads after Tdarr**, you can see which files passed and why Ryokan held the others.

The feature is off by default. To preview, mount Tdarr's entire `DB2` directory read-only into Ryokan. Set these environment variables and restart Ryokan. Use the same library paths in both containers.

```yaml
environment:
  RYOKAN_TDARR_DB: /tdarr/DB2/SQL/database.db
  RYOKAN_TDARR_CLEANUP: preview
volumes:
  - /srv/tdarr/server/DB2:/tdarr/DB2:ro
```

Replace the host path with your installation's DB2 directory. Ryokan needs the SQLite database, its journal files and the sibling `JobReports` directory. Preview reports eligible files. Set `RYOKAN_TDARR_CLEANUP` to `apply` to permanently remove eligible download originals. Remove the setting to turn the worker off.

Ryokan checks one due file at a time while post-processing is enabled. It links the exact import to a successful Tdarr job and a healthy library file. It checks episode coverage, release requirements, video characteristics, chapters, attachments and sample playback.

A completed Tdarr job can deliberately remove audio or subtitle languages. Ryokan accepts those omissions when the job report identifies the input tracks and shows that Tdarr installed the checked output. **Downloads → Sources & cleanup** lists the omitted tracks. For example, a release that requires Japanese audio and selectable English subtitles can qualify after Tdarr removes a French subtitle. If Tdarr also selected a German subtitle, Ryokan checks that it survived.

Required languages, good-enough audio languages present in the original, and tracks with an unknown language stay protected. Ryokan checks the contents and timing of the retained tracks. When a flow or report cannot establish the selection, every original track must pass. Only supported Matroska files with complete evidence qualify. Jobs with separate audio or subtitle files stay available for review.

For AAC tracks explicitly selected by Tdarr, Ryokan allows millisecond rounding when each compressed packet matches in order. A second check covers rare 2 ms shifts in AAC-LC at 44.1 or 48 kHz. If the probe omits the profile, Ryokan requires an exact match to the two-byte stereo AAC-LC decoder configuration at the reported sample rate. At least 99% of timestamps must match exactly. Each early group must return to the original timestamp within eight packets. Ryokan also checks the decoder configuration, sample clock, packet durations and final timestamp. A sustained shift, changed audio or an uncertain mapping keeps the original. Subtitle timing still has to match exactly.

Eligible sources are successful NZBGet jobs with completed-download removal enabled, and private receive-only outputs with a verified selection. Native torrent data, outstanding reviews, active client references and interrupted removals stay available for review. Older NZBGet imports qualify when a saved receipt proves that the original and the library file shared the same inode. Enable preview or apply during new copy imports so Ryokan can compare separate files at import time. Other historical jobs appear as a count for separate review.

Renaming a download client, changing the default client or saving cleanup preferences preserves ownership evidence for earlier grabs. Ryokan still honors the current cleanup switches. Changing the client type, address, credentials, category, download path or enabled state puts earlier grabs and grabs from that same second on hold, even if you undo the change. These rules also apply to rejected downloads with verified replacements. Older holds remain in place when Ryokan cannot tell what changed.

Keep a backup from before upgrading if you plan to roll back. Older Ryokan versions reject backups that contain the new client ownership trigger.

**Protected** means the torrent client manages the file. No action is needed. **Waiting** means the library still has its original file. Ryokan checks again in an hour. **Held** means that a check failed. Ryokan keeps the original and retries the next day.

Before removing an original, Ryokan records a private staging path and moves the file there. It rechecks the staged file and library copy before deletion. If the operation is interrupted, **Sources & cleanup** keeps the original name and staging path visible above the latest 50 checks. Check both locations before taking any action. Ryokan will not automatically retry an interrupted removal.

### Intentional changes to a replacement that meets the target

Set `RYOKAN_TDARR_TARGET_CLEANUP=preview` to check a narrow set of additional changes. The default is off. **Downloads → Sources & cleanup** shows the effective mode and the reason for each hold.

| Base cleanup | Target cleanup | Effect on originals that need this exception |
|---|---|---|
| Off | Any | No worker runs |
| Preview or apply | Off | Keep the original under the usual comparison rules |
| Preview | Preview or apply | Keep and report |
| Apply | Preview | Keep and report. Ordinary cleanup continues |
| Apply | Apply | Remove only the verified download original |

Use preview for **both** settings to keep every download checked by this worker. Target previews stay held until the next daily check. Switching both settings to apply still requires a fresh check.

Ryokan requires a verified Tdarr stream map and a library file that reaches the release's configured target using embedded tracks. It can accept a missing progressive flag, a reported frame rate rounded within 0.01%, or one required dialogue subtitle becoming the default when there was no previous default. That subtitle must be the only one in its language on each side. A signs-only or forced track cannot qualify.

The same target setting covers two narrow timing checks.

- For mapped stereo AAC-LC at 44.1 or 48 kHz, the decoder configuration and every compressed packet must match in order. Both tracks must start at zero. Ryokan checks each timestamp against the 1,024-sample clock. It allows up to seven consecutive rounded steps that follow the previous packet's duration, with at most 4 ms difference and at most 2 ms at the end.
- For all target exceptions, Ryokan decodes both videos in full. This can take longer. The frames must be progressive and the counts must match. Normally, the first and last timestamps must match exactly and the rest must agree within 1 ms. If the original follows decimal 23.976 fps and the replacement follows 24000/1001 fps, Ryokan can verify each frame against its own clock instead. Both tracks must start at zero and the difference must stay within 2 ms throughout.

All other checks still apply, including ownership, episode coverage, playback, chapters, attachments and retained track contents. A timeout or uncertain result keeps the original.

## Checking originals that predate import receipts

Use `--verify-historical-sources` to investigate older single-episode NZBGet copies and hardlink imports. This read-only command accepts an absolute download directory and 1–32 distinct Ryokan grab IDs. Use the grab ID recorded by Ryokan. The client assigns its own job number. Run one small batch at a time when the disks are quiet. Comparing tracks can read both videos in full.

The command uses the existing Ryokan database, configured clients, media and recovery directories, FFmpeg and ffprobe. The read-only Tdarr mount above allows Ryokan to verify transcodes of hardlinked imports. It starts no server or scheduled jobs. With these paths available inside the running container, an example check is

```sh
docker exec ryokan /app/ryokan --verify-historical-sources /data/downloads 12 23
```

The download, library and configured recovery directories must be accessible, absolute, canonical and separate. The check queries all configured clients for active references. It requires a unique successful native history entry for NZBGet. Native torrent data always stays protected, including archived jobs. An NZBGet job directory must contain only the recorded download. Packs, ambiguous episode mappings, open reviews and conflicting receipts stay on hold.

For a copied download, the library file had its own filesystem identity from the start. Ryokan compares the media directly. It also uses this comparison when Tdarr is unconfigured or the import cannot be connected to the current filename. This requires matching video initialization, compressed video packets and timing, along with the audio, subtitle, attachment, chapter and playback checks. A re-encode can meet your quality target and still fail this comparison. Missing import activity, an unexplained rename or a change to the client connection keeps the download on hold even when the media matches.

### When the library file was renamed

For a single rename within the same directory, mount a private archive read-only and set `RYOKAN_TDARR_HISTORY` to its absolute container path. Only expose these two files.

- `tdarr-before.sqlite` is a standalone, checkpointed SQLite backup from before the rename. Use a consistent backup made with SQLite's backup facility.
- `renames.json` contains an array of recorded moves, up to 8 MiB. Use the paths as seen by Ryokan. The identity comes from the **pre-move** file stamp. Its fields are version, size in bytes, modification time in nanoseconds since the Unix epoch, device and inode.

```json
[
  {
    "series_id": 42,
    "before": "/data/anime/Example/Season 01/Old.mkv",
    "after": "/data/anime/Example/Season 01/New.mkv",
    "identity": "v2:12345678:1767225600123456789:Some(19):Some(1234)"
  }
]
```

Leave gaps in the history unresolved. Filling in a missing stamp from today's library file would defeat the check. Ryokan compares the move against the original import, the source file, both Tdarr databases, the worker report and the current file. A missing or conflicting record keeps the original on hold. Unchanged paths can be checked without a rename archive.

### When download client settings changed

To investigate a historical NZBGet import, set `RYOKAN_IMPORT_SNAPSHOTS` for the verifier to the absolute path of a private, read-only directory. Supply two standalone Ryokan SQLite backups. Use `before.sqlite` from after the import but before the settings save, and `after.sqlite` from after the save. Use trusted, checkpointed backups and keep them private because they contain credentials.

For an import with a client hold that passes the live client, activity and title checks, `checks.archived_route_correlated` reports whether the client configuration, grab and import activity match across both backups and the live database. A missing field means no comparison was available. Even matching snapshots cannot rule out changes between backups. The ownership hold stays in place. The automatic cleanup worker never reads these backups.

### Reading the report

Each requested ID produces one JSON line. Read `checks.current_requirements` for the library file’s minimum and target results under the current release settings. Ryokan uses embedded streams for this check. A null result means no stable assessment was available. `checks.independent_media_verified` is true only after a successful direct comparison. The Tdarr path reports its own results in `tdarr_checked` and `tdarr_track_selection_verified`.

`held` lists the reasons in `checks.holds`. A successful track comparison can accompany a video header difference or a client hold. A false check flag can also mean that an earlier check stopped the inspection. If the run is interrupted, keep every file without a complete result.

With `RYOKAN_TDARR_TARGET_CLEANUP=preview`, a mapped replacement that reaches the target but has a preservation discrepancy can also report `checks.target_comparison`. Its status is `verified_media` or `held`. This extra media check leaves the original verdict and all ownership holds intact.

`verified_for_review` means the inspection passed at that moment. **Neither result authorizes deletion.** The command has no apply mode, creates no cleanup receipts and cannot enroll a file in automatic removal. Store the report privately.

## Downloads after removing a release

When you remove a release and ask Ryokan to delete its files, the library files follow your recycle-bin setting. Ryokan also records which download client and job supplied the release. You can still see downloads that need attention after the release leaves the library. Open **Downloads → Sources & cleanup → Downloads left after release removal** for the job, its recorded path when available, and the reason it was kept.

For a successful NZBGet import, Ryokan can compare the original files with the recycled library copies. It removes the verified originals when the import receipts, client ownership and complete set of files agree. For a uniquely owned NZBGet job still downloading, Ryokan pauses the job and confirms that the client stopped it. The partial files remain available for review.

A client can remove a job from its history while leaving the files on disk. A successful response from the client alone cannot establish that space was freed. Shared packs, protected seeds, and sources with uncertain ownership require separate handling. A tracking-only removal keeps the media.

## Failed downloads with a later import

Open **Downloads → Sources & cleanup** and select **Check failed NZBGet grabs for later imports**. Ryokan lists a failed grab when it has a later import from another source for each requested episode and the catalog still identifies those imports as current. A pack that filled only part of the gap stays out of the list.

This report is read-only. For example, an episode might have a later playable file while the failed download also contains a different cut or an unaired special. For new NZBGet files that fail a confirmed minimum requirement, Ryokan also records the file identity, episode numbers and reason in Activity. Older attempts can lack that evidence.

Set `RYOKAN_FAILED_NZBGET_CLEANUP=preview` to check newly recorded rejections automatically. Set it to `apply` to remove eligible source videos. The default is off. Enable post-processing and completed-download removal. When NZBGet chooses the output folder by category, set `RYOKAN_FAILED_NZBGET_ROOT` to that category’s absolute completed-download directory as seen by Ryokan. Ryokan checks the native category and actual job directory before removal. You can keep failed-job removal off.

Ryokan checks one rejection at a time. When an import places a matching episode, Ryokan schedules the failed download for another check immediately. Episodes that a pack skipped keep their existing schedule.

If Tdarr finishes first, Ryokan can compare the rejected file against the accepted download before retiring it. The check covers up to four recent rejections per file. Ryokan saves the comparison only when the verified Tdarr cleanup commits. Before removing a rejected download, it checks both file identities again and verifies the current library file against the release requirements and every track in the rejected file. A missing comparison, an interrupted removal or a changed file leaves the rejection for review.

The job must contain one rejected episode in one independent Matroska file. A single plain-text `.nfo` with the same filename stem can accompany it. Ryokan accepts nonempty UTF-8 notes up to 64 KiB, checks that the note stays unchanged and leaves it and its folder in place. Other files, subdirectories, links and ambiguous names block cleanup. The replacement needs a separate import receipt, a verified current file identity and a passing check against the effective release requirements. New torrent and Usenet import receipts record the installed file identity. Older imports need an existing retained-file receipt. Ryokan compares video packets and timing, chapters, attachments, and audio and subtitle packets. It also checks playback and looks for other owners, including other clients. Files with conflicting evidence, external tracks, or different encodes can stay on hold. The Downloads report shows the reason for each checked job in the latest 25 eligible entries. It lists all interrupted cleanups separately. Ryokan moves the verified video into a private staging directory before deleting it. If the operation stops, the Downloads report shows the staging path for review. Completed cleanup appears in Activity. The failed grab and NZBGet history remain available.

### Different video encodes

Use `RYOKAN_FAILED_NZBGET_CUT_CLEANUP=preview` to check rejected downloads against a different encode. This is off by default. **A passing comparison can discard optional audio, subtitles and other extras found only in the download.** Set both `RYOKAN_FAILED_NZBGET_CLEANUP` and `RYOKAN_FAILED_NZBGET_CUT_CLEANUP` to `apply` to allow that removal. The extra preview setting covers only this comparison. The main setting still controls exact copies.

The same job, ownership, import and file identity checks apply. The failed file must still fail a minimum requirement, and the library file must reach the release’s current target with embedded tracks. Ryokan checks the unpacked title and episode, decodes the audio, and looks for readable text cues throughout the episode for required subtitle tracks. Language checks use the declared languages. English subtitles must also pass the English dialogue check in each third of the episode. Image-only subtitles cannot supply this text evidence.

A different opening video packet triggers the full comparison. Ryokan checks the timing and compares every episode picture at reduced resolution, including motion throughout the episode. A JPEG or PNG cover attached after the main library video is allowed. A second playable video requires review. This is a conservative similarity check. It cannot prove pixel identity or distinguish every small edit.

Ryokan can account for a constant clock offset when both videos start within 100 ms of zero and the offset varies by at most one millisecond across the matched frames. It can also account for up to six seconds of extra black frames in one file, counting both ends together. These frames must pass a full-resolution black check, with silence on every audio track and no overlapping subtitle cues. Ryokan never skips an interior frame or edits the files to align them. Drift, conflicting padding, alternate cut markers, unsupported media, incomplete checks and timeouts leave the download for review. The full comparison runs in the background, one pair at a time, with a 30-minute limit.

A successful preview appears with the failed download’s check reason. Enabling both apply settings schedules another verification before removal. Activity records the matched frame count, the first matched time difference in microseconds and the leading and trailing padding frame counts for each file. This setting does not change library files, change normal import rules or override a missing migration receipt.

When Tdarr replaces a verified single-episode hardlink import, the protected torrent file can still identify the original import. With `RYOKAN_TDARR_DB` configured, Ryokan checks that file against the original import record and verifies Tdarr’s completed worker and health records for the current library file. It compares the rejected download directly with the current library encode, including the target, playback and cut checks above. It repeats the Tdarr check before removal. A pending job, changed file or missing link in that history keeps the download for review. Only the rejected NZBGet video can be removed. The torrent file and its client job stay intact.

### Duplicate rejected downloads

Set `RYOKAN_FAILED_NZBGET_DUPLICATE_CLEANUP=preview` and configure `RYOKAN_FAILED_NZBGET_ROOT` to compare two rejected downloads of the same episode. The main failed-source setting must also be on. Both settings must be `apply` to delete a duplicate. This check is off by default.

Ryokan checks at most one pair per cleanup cycle. Both jobs need original rejection receipts, separate inactive files, the same client and episode, and matching current ownership. Reconstructed jobs, partial imports, active downloads, conflicts and recovery claims stay protected. Equal sizes qualify a pair for a full SHA-256 comparison. A confirmed mismatch keeps both files and ends duplicate checks for that pair of attempts. Temporary holds retry after a day.

Different edition labels are allowed only when the two videos match byte for byte and both filenames confirm the same ordinary episode. Comparisons of different encodes still hold possible alternate cuts.

For retries that moved together before Ryokan recorded fingerprints, enable `RYOKAN_FAILED_NZBGET_TRANSFER=verify` as well. Each job needs its own original inspection, rejection and failure records. Both files must have moved between the same two filesystems, with separate identities, unchanged paths, sizes and exact modification times. Ryokan reads both files and compares their full digests. This proves they are identical today and allows removal of one redundant copy only. It never creates a historical fingerprint or authorizes removal of the last copy.

For identical videos, Ryokan keeps the older rejection and removes only the redundant video, even if a library replacement is still pending. The surviving video remains subject to ordinary replacement checks. A duplicate decision never marks the episode as imported. **Downloads → Storage** shows the last comparison. Activity records the surviving job and comparison digest. An interrupted removal protects both jobs for review.

### Moving storage

The failed-source worker records SHA-256 fingerprints of eligible rejected files and their verified installation identities as it checks them. Run it in preview with the completed category root configured **before moving** the files. Give pending checks time to finish. A download can receive its own fingerprint while waiting for a replacement. Copy the Ryokan database with the media and preserve absolute container paths, file sizes and exact modification times.

On the destination, set `RYOKAN_FAILED_NZBGET_TRANSFER=verify` and the same explicit `RYOKAN_FAILED_NZBGET_ROOT` to allow a filesystem change. Start with failed-source cleanup in preview. Each changed file needs an original fingerprint tied to the same attempt and matching bytes on a different device. A verified Tdarr handoff requires both original fingerprints and the same recorded comparison. An unchanged endpoint of that handoff must retain its original file and directory stamps. All normal client, library, playback and ownership checks still apply.

Changing the setting cannot recover missing historical fingerprints. Same-device replacements, renamed paths, unverifiable moves and files over the 16 GiB fingerprint limit stay outside transfer verification. A file read that exceeds five minutes stops the check. Keep verification enabled while applicable jobs still refer to the prior filesystem. Ryokan keeps the original receipts intact.

### Automatic download inventory

With post-processing enabled, an explicit `RYOKAN_FAILED_NZBGET_ROOT` and failed-source cleanup set to `preview` or `apply`, Ryokan checks the completed category about a minute after startup and then hourly. Open **Downloads → Storage → Automatic cleanup** for the last successful inventory. Expand a reason to see the affected jobs. The counts can overlap the recorded originals below. Unmatched videos may belong to another application. Their size excludes shared hardlink blocks on Unix and does not indicate reclaimable space.

For older failed NZBGet jobs, Ryokan can recover the original inspection when the recorded attempt, release, episode, provider, client route and file identity still agree. Only a single independent MKV in its own job directory can qualify. Ryokan queues up to 16 recovered jobs per pass for the same ownership, playback, track and replacement checks described above. Preview records decisions and keeps the files. Apply removes only verified download copies. Keep the explicit root configured for a recovered job to proceed.

The inventory keeps a changed filesystem identity for review unless an original rejection receipt and the storage transfer checks establish continuity. A new scan cannot establish which file was present during an older attempt. Unknown paths, packs and other clients remain outside automatic recovery. When regular NZBGet cleanup removes an imported original, Ryokan records that outcome on the matching retained file. A file that was already absent remains unconfirmed.

To include additional directories in the report only, set `RYOKAN_GC_REPORT_ROOTS` to a platform search path of separate absolute directories (colon-separated on Linux). Keep all roots separate from each other, the library and recovery directories. The inventory skips links and stops on a read error or if it exceeds 100,000 entries or 16 directory levels. A failed inventory retries after five minutes.

Run `ryokan --audit-downloads` with the same database and root settings for a read-only JSON inventory. It uses no clients, makes no media changes and never schedules a cleanup. Jobs that still need live verification remain on hold.

### Retired duplicates and failed transfers

These two checks are **off by default**. Enable post-processing, set `RYOKAN_FAILED_NZBGET_CLEANUP=preview` and set `RYOKAN_FAILED_NZBGET_ROOT` to the dedicated completed category. Choose either or both checks below. Use absolute paths as seen by Ryokan. Keep each root separate from the other download roots, the library and recovery directories.

| Check | Preview setting | Example root |
|---|---|---|
| Retired qBittorrent file with an identical NZBGet copy | `RYOKAN_CROSS_CLIENT_CLEANUP=preview` | `RYOKAN_RETIRED_QBIT_ROOT=/data/downloads/qbittorrent/completed` |
| Incomplete work from a failed NZBGet job | `RYOKAN_FAILED_NZBGET_INTERMEDIATE_CLEANUP=preview` | `RYOKAN_FAILED_NZBGET_INTERMEDIATE_ROOT=/data/downloads/nzbget/intermediate` |

Open **Downloads → Storage → Retired duplicates and failed transfers** to see previews, holds and removals from the last seven days. Discovery runs about a minute after startup and then hourly. Each queue checks one job per pass, normally once a minute. Ryokan retries holds after a day.

For a **retired duplicate**, Ryokan checks that the blocked single-file torrent has already left qBittorrent. Both rejected downloads must have matching episode and inspection records and identical full SHA-256 digests. Ryokan removes only the retired file. The NZBGet copy stays available for review unless it independently qualifies for cleanup after a verified replacement. This check never stops, removes or changes a torrent.

To also check **retired episodes against the library**, set `RYOKAN_RETIRED_QBIT_CUT_CLEANUP=preview` alongside the retired duplicate settings. This additional check is off by default. It runs only when there is no candidate NZBGet duplicate. A conflict or failed duplicate check still holds the file.

Ryokan requires a confirmed failure under current settings and one later independent import for that episode. A changed library file needs direct Tdarr evidence. Different encodes must pass full picture and timing comparisons and verify the configured target, audio and selectable dialogue. Matching durations alone are insufficient. Sources with matching opening video packets must pass strict preservation checks. The library file may be hardlinked to a seed. Ryokan only reads it.

After checking the preview, set all three switches (`RYOKAN_FAILED_NZBGET_CLEANUP`, `RYOKAN_CROSS_CLIENT_CLEANUP` and `RYOKAN_RETIRED_QBIT_CUT_CLEANUP`) to `apply` to allow permanent removal of the retired download. Ryokan repeats the verification on each attempt. A returning torrent, a shared source, a disputed episode or an unverifiable cut keeps the download in place.

For **failed transfers**, the configured path must match NZBGet's native `InterDir`. Ryokan checks failed history at least a day old, a unique later import, the installed file identity and the current minimum requirements. A changed identity needs a matching Tdarr record. Only provably incomplete work, such as a sparse video with missing articles or a numbered archive with missing parts, and its matching repair files can qualify. Two identical inspections at least five minutes apart are required for removal. A complete video, an unexpected file or an uncertain owner keeps the entire job on hold.

**Removal is permanent.** Set both the main failed-source switch and the desired check to `apply` to allow it. The main switch also controls ordinary failed-source cleanup. The intermediate check can discard the local pieces needed for manual repair even when failed-job removal is off. NZBGet history stays intact. Ryokan repeats the checks before removal, skips shared download files and records the staging path first. If interrupted during removal, inspect the recorded paths in Storage before taking further action. Ryokan will not automatically retry an interrupted removal.

## Rejected torrent files

**Downloads → Storage** shows rejected single-file qBittorrent jobs when a blocked job has a retirement record and a file of the recorded size remains at that path. The path and size help locate the file. They do not prove ownership or make it eligible for automatic deletion.

Removing a rejected torrent job does not remove its downloaded files. The
one-time administrative tool `scripts/source_cleanup.py` can move eligible
retained files into recoverable quarantine. It does not free disk space.
Quarantine has no automatic expiry.

This tool is intentionally bounded. It handles completed, still-blocked source
retirements with one exact owner and a saved native file manifest. It reads all
configured qBittorrent categories and NZBGet queue and history entries, including
hidden history. Unsupported or unavailable clients prevent a complete inventory
and stop the operation. Active, shared, changed or ambiguous files stay in place.

Use a cold database backup and the reviewed deployment procedure. Before apply
or restore, hold acquisition and post-processing through Ryokan's settings,
disable client routing, finish open file selections, and stop Ryokan. The tool
also requires Ryokan's existing library lease. Do not change the database with
SQL to bypass these guards.

Use absolute, canonical host paths. Map `/data` through `--data-root` and
`/config` through the database directory. The quarantine directory is fixed to
`source-quarantine` beside the database. Store each receipt under
`source-cleanup` beside the database. Example:

```sh
python3 scripts/source_cleanup.py preview \
  --db /srv/ryokan/ryokan.db \
  --data-root /srv/data \
  --source-root /srv/data/downloads/qbittorrent/completed \
  --compat-root /srv/data/anime-jellyfin \
  --plan /srv/ryokan/source-cleanup/retained-batch.json
```

Review the receipt. Run the same command with `apply` instead of `preview` after
the service is stopped and its settings are held. Keep the receipt and tool
with the backup. Run the host operation under a supervised terminal or one-shot
service so a browser or SSH disconnect does not interrupt it.

Only exact regular files move. Each move uses an atomic no-overwrite rename on
one filesystem. There is no cross-filesystem copy/delete fallback. The tool
records the file identity and saves each state before and after movement. A
second apply reconciles an interrupted move. It does not sweep directories.

To restore, use the same paths and receipt with the `restore` command while
Ryokan is held and stopped. Restore refuses existing targets and changed files.
It keeps source blocks and native client state unchanged. A restored file does
not become accepted for seeding.

The Downloads page displays recorded cleanup outcomes. These receipts are
administrative records, not live file verification or permission to delete.
Library files, recovery entries, import history, proofs, language settings and
native file selections are outside this tool's mutation scope.

Validation:

```sh
python3 -m unittest discover -s scripts/tests -p 'test_source_cleanup.py'
```
