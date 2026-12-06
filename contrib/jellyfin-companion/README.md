# Ryokan Companion for Jellyfin

The companion presents a franchise as one series in your Jellyfin **Anime** library. Each release with media appears as a named season. A film appears as a season with one playable item. The watch guide labels TV series, films, OVAs, and specials and keeps optional branches separate from the main route.

Jellyfin scans a folder of symbolic links to the original media and reads local metadata for the series and its seasons. Jellyfin clients browse a standard series. Jellyfin Web also shows the watch guide next to the native season list. [Shoko virtual file system](https://docs.shokoanime.com/jellyfin/concepts/virtual-file-system)

## Install from Jellyfin

Native grouping requires Ryokan Companion 0.2.0. It was tested with Jellyfin 12.4.0.

1. Open **Dashboard → Plugins → Repositories**.
2. Add **Ryokan OVA** with this repository URL.

   ```text
   https://raw.githubusercontent.com/MajorSchloch/Ryokan-OVA/jellyfin-plugins/manifest.json
   ```

3. Open **Catalog** and install or update **Ryokan Companion**. Restart Jellyfin.

[Plugin releases](https://github.com/MajorSchloch/Ryokan-OVA/releases?q=jellyfin-companion)

## Group one franchise

1. Copy the example guide to `Jellyfin.Plugin.RyokanCompanion/franchise.json` under the Jellyfin plugin root. On the official container the root is `/config/plugins`. On the LinuxServer image it is usually `/config/data/plugins`. [Monogatari guide](examples/monogatari.json)
2. Confirm that the releases in the guide have AniList IDs in the **Anime** Shows library. To use a Shows library with another name, set `LibraryName` in the plugin configuration.
3. Run **Prepare Ryokan native franchise** under **Dashboard → Scheduled Tasks**. Review `native-franchise/layout.json` in the plugin data directory for the seasons and their source videos. The task prepares a preview before changing what Jellyfin lists.
4. Back up the Jellyfin configuration and database. Stop playback in the franchise.
5. Run **Activate Ryokan native franchise**, then open the franchise under **Anime → Shows**.

Activation verifies the new series and episode mapping, then transfers watched status, resume positions, play counts, last-played dates, and favourites. Jellyfin assigns new item IDs to the grouped items. Old links can stop working. The transfer receipt is saved in `native-franchise/playback-migration.json` with access restricted to the Jellyfin service account.

Once the new series and progress pass verification, the plugin hides the covered release folders and removes its matching pilot collection from 0.1.0. The original files and any existing external audio or subtitle files play through links. Manage the original media through Ryokan.

The pilot prepares one guide at a time and groups the indexed releases with an exact video mapping. A source folder shared with another library or an overlapping episode mapping stops activation. A release with new video paths or broken links can reappear individually on the next scan so its media stays accessible. New releases remain available through their regular library entries until a later layout includes them.

The Web entry loader uses the bounded response capture from WatchGuard. The guide reads data with the current Jellyfin user's library access. [WatchGuard](https://github.com/MajorSchloch/jellyfin-plugin-watchguard)

## Build and verify

Build the plugin with the .NET 10 SDK.

```sh
dotnet restore --locked-mode
dotnet build -c Release --no-restore
```

Run the test with a disposable Jellyfin server and generated media.

```sh
python3 tests/verify.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
```

Pass `--legacy` with the 0.1.0 DLL to rehearse removing the old pilot collection. Pass `--watchguard` with the WatchGuard DLL and `--playwright` with the installed Playwright package directory for the desktop and mobile Web checks. The browser test opens the named season and starts playback from the saved resume position.

Pass `--catalog` with the published manifest to check that the plugin installer extracts the exact build.

The Monogatari example uses the published first-watch route. The Koyomi Vamp compilation is an optional branch. The Darker than Black example places the Origins OVA between the two TV seasons. [Monogatari watch order](https://animeinorder.com/monogatari-watch-order#recommended) · [Koyomi Vamp](https://anilist.co/anime/181970) · [Darker than Black guide](examples/darker-than-black.json) · [Origins](https://anilist.co/anime/7338)
