# Franchise folders and Jellyfin paths

The library uses a general franchise model. A franchise can contain one release or many releases. Its selected releases retain their AniList IDs, episode numbers, monitoring settings, and individual metadata.

The physical layout is `<media root>/<franchise>/<release>/...`. Existing flat release folders remain supported. The franchise page uses release metadata to order its rows.

## Browse and manage franchises

The library opens with one poster per franchise, including one-off titles. Select **Show individual releases** to see separate release cards and use release bulk actions. This preference survives reloads and visits to the table view.

Franchise posters show up to two alternate names for the main release when available. Library search finds a franchise by any known member title, including English, Romaji, and native names. A custom-list filter includes a franchise when one of its tracked releases belongs to the list. Sorting uses the franchise title, its latest addition, or the main title's personal score.

Ryokan chooses the main release for display independently of the release that created the folder or started the follow. It prefers a verified first-watch guide when available. Otherwise it looks for a clear sequence of tracked TV or online seasons that have started airing. It skips recaps and side stories and can also represent a film or OVA series. If only season 2 is in your library, it can supply the poster and rating until season 1 joins.

Jellyfin Companion 0.16.1 or later checks these choices against the actual seasons and their local metadata. It keeps existing images, including custom artwork. An uncertain match leaves the grouped metadata in place. Choosing a display release never moves files, changes a follow or reorders playback.

Open a franchise poster to see release rows with covers, formats, dates, monitoring and follow settings. The default order is **Premiere date**. **Watch order** uses known prequel and sequel links within the franchise and falls back to premiere order if the links conflict or are unavailable. Releases with no episode monitoring or follow selection appear dimmed. Use **Hide releases with no monitoring or follow** to hide those rows.

Parent and release bars distinguish available, downloading, missing, future, unmonitored and unknown episodes. Only aired, monitored episodes absent from disk and active downloads count as missing. Unreleased and unmonitored episodes stay neutral. Partial premiere dates retain their precision.

**Choose releases & follow** separates current release choices from future formats. Existing library entries keep their monitoring and files. Selected outside entries are added with episodes monitored. One follow covers the franchise. Under **Advanced organization**, **Release to follow from** supplies the default folder name. You can also preview files there. **Save selection and follow** saves the choices. **Back to franchise** and **Cancel** leave without saving.

A release detail page links back with **Part of [franchise]**. Releases with no saved parent still offer **Explore franchise**.

Saved franchises have local page addresses independent of their folder names and provider IDs. Metadata refreshes and identity promotion preserve them. Supported moves preserve the remaining parent's address; moving every member into a new parent keeps previous addresses usable through aliases. Browsing and view changes do not move files or change selections.

Saved storage membership defines the grouping boundary. Cached provider relations can suggest outside releases, but cannot merge two saved parents. An outside release linked to more than one saved parent is not assigned to either automatically.

## Default paths and existing libraries

Fresh installations assign a franchise parent to every new release. A one-off uses `Title/Title`. Names contain no generated date, format, or provider ID. A collision can add a year or numeric suffix. Custom release-folder templates still apply to the release name.

Storage membership is separate from download follows and selections. A folder move does not create a follow or start a download. Stored membership keeps the library group intact when relation caches expire.

The path planner uses provider IDs, cached anime relations, and explicit storage choices. It can reuse a known franchise through an untracked intermediate release. Main releases take priority over promotional specials, music, and identified side stories when a new parent needs a name. It does not compare similar title text. An ambiguous link between two saved franchise folders requires review. A later metadata refresh never renames a stored path.

Existing installations retain their path policy on upgrade. After a preview and backup, stop Ryokan and enable the new default with the existing data and media mounts:

```text
/app/ryokan --enable-franchise-folders
```

This command records existing nested paths and changes future assignments. It moves no files and changes no download selections. It replaces the old default `{series.title} ({series.year})` template with `{series.title}`. It preserves custom templates. The command is safe to repeat.

Add Series, automatic tracking, manual-import previews, and external request lookups use the same planner. A new folder assignment must use `Franchise/Release` after adoption. Existing flat paths remain valid until an explicit migration.

The eventual Jellyfin view should show one franchise entry with its releases and watch order inside. Ryokan supplies storage and compatibility support for that view. Its franchise pages do not change Jellyfin’s presentation.

## Browse releases before adding them

In **Add Anime**, open a franchise to see **First watch** when a route is available. A **Suggested order** follows matching prequel and sequel links. Each released title needs a confirmed premiere date in that order. Announced sequels can appear under **Coming up**. Curated guides take precedence, including guides in **Branch map**.

If one part has both a TV arc and a film, **Choose one version** groups them into a single step. Both must be finished, name each other as alternatives and connect the same two releases. For example, watch either version of Mugen Train before Entertainment District. The TV arc starts selected unless you already track, skipped or excluded either version. You can switch to the movie or skip the step. Use **All releases** if you want both.

Choose **Review additions** to check the list before adding anything. A suggested route checks only released or airing entries outside your library. Extras, future titles, previously skipped releases and sync exclusions stay unchecked. Use **All releases** to see everything, or **Branch map** to explore alternatives when the catalog is incomplete or has several possible paths. Suggestions do not change episode numbering, file matching or Jellyfin playback order.

Release detail pages use provider identities: `/anime/anilist/130003` for an AniList release, or `/anime/mal/5680` for a MAL release. The same URL works before and after the release enters the library. Browsing can cache metadata, but does not create a library entry, follow, media folder, or download.

Search result covers and titles open these Ryokan pages. Provider links remain available separately. Relation cards, franchise pages, and franchise previews also link to release details. A tracked release shows its library controls; an untracked release offers **Add to Library**. Releases with a saved parent link to its franchise page. Other releases offer **Explore franchise**.

The release **Episodes** tab shows effective audio, subtitle and quality requirements with their source: app, franchise or release. **Edit requirements** opens Settings. Monitoring and upgrade controls apply to that release. **Search monitored episodes** can download matching files; **Choose a batch** opens release selection. Removal keeps its existing confirmation.

**Original language hint** uses AniList's country of origin and is marked as inferred. It does not confirm audio or change requirements. Old caches show **Unknown** until the normal metadata refresh includes country data. Explicit language exceptions remain in effect.

Legacy `/series/<library row id>` bookmarks redirect to the provider page. The existing `?by=anilist` links still identify provider IDs explicitly. Mutation and playback APIs retain their library row IDs. An AniList ID that equals another release's library row ID cannot select that release.

A franchise remains a Ryokan group of releases. Its follow owner is a release, not a provider identity for the whole franchise. Browsing a release or its franchise preview does not save a follow or move files.

## Jellyfin compatibility view

Jellyfin's TV library can interpret a franchise folder as a series and its release folders as seasons. A private Jellyfin 12.4.0 rehearsal confirmed that this loses the releases' separate provider identities.

The optional compatibility view gives Jellyfin its original flat paths through managed directory links. Ryokan retains the physical franchise paths. The view copies no media. A persisted alias keeps a release's Jellyfin path stable after its physical folder moves.

Set both variables in Ryokan:

```text
RYOKAN_JELLYFIN_VIEW_ROOT=/data/anime-jellyfin
RYOKAN_JELLYFIN_VIEW_SOURCE=/data/ryokan-anime
```

The first path must be writable inside Ryokan. The second names the real-media mount inside Jellyfin. It can differ from the real-media mount inside Ryokan.

For a media root at `/srv/media/anime` on the host, the required mounts are:

| Consumer | Host directory | Container path |
| --- | --- | --- |
| Ryokan | `/srv/media/anime` | `/data/anime` |
| Ryokan | `/srv/media/anime-jellyfin` | `/data/anime-jellyfin` |
| Jellyfin | `/srv/media/anime-jellyfin` | `/data/anime` |
| Jellyfin | `/srv/media/anime` | `/data/ryokan-anime` |

Keep Jellyfin's configured library path at `/data/anime`. Ryokan reports new videos under the saved release alias at that path. Set `RYOKAN_JELLYFIN_LIBRARY_ROOT` only if Jellyfin sees its library at a different path from Ryokan's media root. Keep Tdarr on the real media root. Preserve each consumer's existing access permissions.

Ryokan builds the view at startup, before and after automatic imports, after manual imports, and during file removal. Periodic post-processing also reconciles the view. A release appears after it has a video or stream file. Folders with only artwork or NFO files stay out of Jellyfin. Ryokan retains files, metadata and the saved alias so the same link can return when media appears.

New movie imports use the movie title and release year for the filename. In a Jellyfin Shows library, the season folder and matching NFO still identify the movie as season 1, episode 1. Older numbered movie files remain readable. TV episodes use the Episode file template in General settings.

The view refuses foreign files, changed links, overlapping owners, and another root's state file. Its pending state supports interrupted link updates. Keep `.ryokan-library-view.json` and the `series_library_aliases` database table with the recovery material.

## Review and move a release

The commands below use placeholders. Replace them with IDs and paths from the reviewed franchise preview.

```text
/app/ryokan --preview-library-folder SERIES_ID 'Franchise/Release'
/app/ryokan --move-library-folder SERIES_ID 'Franchise/Release'
```

The preview is read-only. The move requires Ryokan to be stopped because it takes the application's library lease. Stop other writers and consumer scans for the cutover. Keep torrents seeding. Preserve any existing Tdarr pause.

Back up both applications' metadata and Compose files before the cutover. Record every old and new path. Initialize and verify the compatibility view before changing Jellyfin's mount. Check current file observations again before applying the reviewed moves.

The move renames the whole release directory on the same filesystem. It preserves media, subtitles, artwork, NFO bytes, and directory identity. Linked paths, mount changes, occupied destinations, and overlapping owners require review. Resolve affected recycle-bin entries first.

An interrupted filesystem move leaves a durable recovery marker beside the database. Normal startup refuses that marker. Repeat the same command to finish the move and database update. The marker binds recovery to the original directory inode. The same completed command makes no further change.

One-off titles can move below their own name, such as `Title` to `Title/Title`. The journal protects the intermediate staging step. The reverse command can restore the original flat layout. It refuses to remove a franchise parent that contains other files.

A tracked release without a current directory receives only its future import path. No empty release directory is created.

For a saved download follow, after every selected release uses its destination, save that follow's future path:

```text
/app/ryokan --set-franchise-library-folder OWNER_ANILIST_ID 'Franchise'
```

New selected releases then receive paths below that franchise. Existing release paths stay fixed. Selected releases must have a verified AniList identity. Saving the same franchise path again is a no-op. A storage-only migration does not need a download follow. The move command records its franchise membership directly.

## Cutover checks and recovery

Start Ryokan first and verify its compatibility view. Then start Jellyfin with the reviewed mounts. Verify the existing item IDs, AniList IDs, artwork search, playback, and watch history for every profile. Check WatchGuard references and Tdarr's cached paths before ending maintenance.

The private compatibility rehearsal kept two releases, two seasons, and three episodes separate. All seven Jellyfin item IDs survived the simulated physical move and a server restart. A custom overview and premiere date survived too.

To reverse a move, stop the writers and use the same move command with the original path. Move all selected releases back before clearing a franchise's saved folder with an empty string. Keep the new binary available for recovery. Restore flat paths before returning to an older Ryokan binary that cannot read nested paths.

## Native franchise groups in Jellyfin

Ryokan exports a franchise catalog into the shared compatibility view. The Jellyfin companion uses it to prepare native series with named seasons and a compact storyline guide. Review and activate the view in Jellyfin after the regular compatibility view works. [Companion setup](https://github.com/MajorSchloch/Ryokan-OVA/blob/main/contrib/jellyfin-companion/README.md#group-the-anime-library)

If you must use a Ryokan build from before the catalog export, move `.ryokan-franchises.json` out of the managed view before startup. Older builds check that this directory contains only their own files.

## Verification

```sh
cargo nextest run --features test-support --lib -E 'test(library_layout) or test(library_move) or test(jellyfin_view) or test(library_paths_tests) or test(franchise_preview)'
```

Coverage includes legacy paths, nested scans, subsequent imports, sibling-safe deletion, future follows, stable aliases, kept files, conflict refusal, interrupted moves, one-off staging, repeat runs, and reverse moves.
