# Ryokan Companion for Jellyfin

The companion links existing anime items in one native Jellyfin collection. In Jellyfin Web, open the collection for the first-watch route and optional branches. Each guide link opens the existing release so Jellyfin can use its saved playback history.

A release has a **format** and a **relation**. For example, Origins is a four-episode OVA and a prequel to Gemini of the Meteor. Its place in the main route is independent of its format. Koyomi Vamp is an optional compilation movie.

## Prepare one collection

1. Build the plugin with .NET 10.

   ```sh
   dotnet restore --locked-mode
   dotnet build -c Release --no-restore
   ```

2. Install the DLL in a new plugin directory under Jellyfin’s plugin root. The build produces `bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll`.
3. Copy [monogatari.json](examples/monogatari.json) to `Jellyfin.Plugin.RyokanCompanion/franchise.json` under the plugin root. On the official container the root is `/config/plugins`. On the LinuxServer image it is usually `/config/data/plugins`.
4. Restart Jellyfin. Confirm that the **Anime** library has scanned the releases with their AniList IDs. To use a library with a different name, set `LibraryName` in the plugin configuration.
5. Run **Sync Ryokan franchise collection** under **Dashboard → Scheduled Tasks**. Open **Monogatari** in **Collections**.

The task resolves AniList IDs in the configured library. It skips ambiguous matches and leaves absent releases without a playback link. It updates only the links in its own collection and refuses to take over an existing collection with the same name. Run it again after a library scan or a guide change. The guide file supplies the route and relationship data for this first version.

Clients with Collections support can open the collection and its native items. The watch order and optional branches display in Jellyfin Web. The guide uses the current Jellyfin user’s library permissions.

The Web entry loader uses the bounded response capture from [WatchGuard](https://github.com/MajorSchloch/jellyfin-plugin-watchguard). The embedded script and stylesheet use the Jellyfin server’s origin.

## Verify in a disposable server

The test creates one collection from generated Monogatari clips on a loopback-only Jellyfin 12.4.0 container. It saves a watched episode and a resume position before the plugin install, then checks both after two syncs.

```sh
python3 tests/verify.py bin/Release/net10.0/Jellyfin.Plugin.RyokanCompanion.dll
```

For Web checks, pass `--watchguard` with the WatchGuard DLL and `--playwright` with the installed Playwright package directory. The browser test uses desktop and mobile widths and opens the native Resume action.

The Monogatari guide uses Ryokan’s existing starting route and the [published first-watch order](https://animeinorder.com/monogatari-watch-order#recommended). The compilation branch follows the [Koyomi Vamp entry](https://anilist.co/anime/181970). [Darker than Black](examples/darker-than-black.json) shows how to record an OVA that fits between two seasons, as described in the [Origins entry](https://anilist.co/anime/7338).
