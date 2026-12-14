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

Eligible sources are successful NZBGet jobs with completed-download removal enabled, and private receive-only outputs with a verified selection. Native torrent data, outstanding reviews, active client references and interrupted removals stay available for review. Older NZBGet imports qualify when a saved receipt proves that the original and the library file shared the same inode. Enable preview or apply during new copy imports so Ryokan can compare separate files at import time. Other historical jobs appear as a count for separate review.

**Protected** means the torrent client manages the file. No action is needed. **Waiting** means the library still has its original file. Ryokan checks again in an hour. **Held** means that a check failed. Ryokan keeps the original and retries the next day.

Before removing an original, Ryokan records a private staging path and moves the file there. It rechecks the staged file and library copy before deletion. If the operation is interrupted, **Sources & cleanup** keeps the original name and staging path visible above the latest 50 checks. Check both locations before taking any action. Ryokan will not automatically retry an interrupted removal.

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

The job must contain one rejected episode in one Matroska file. The replacement needs a separate import receipt, the same current file identity, and a passing check against the effective release requirements. New torrent and Usenet import receipts record the installed file identity. Older imports need an existing retained-file receipt. Ryokan compares video packets and timing, chapters, attachments, and audio and subtitle packets. It also checks playback and looks for other owners, including other clients. Files with conflicting evidence, external tracks, or different encodes can stay on hold. The Downloads report shows the reason for each checked job in the latest 25 eligible entries. It lists all interrupted cleanups separately. Ryokan moves the verified video into a private staging directory before deleting it. If the operation stops, the Downloads report shows the staging path for review. Completed cleanup appears in Activity. The failed grab and NZBGet history remain available.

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
