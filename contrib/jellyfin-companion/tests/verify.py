"""Exercise a native franchise migration against a disposable Jellyfin 12.4.0 server."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
import xml.etree.ElementTree as ET

ROOT = Path(__file__).resolve().parents[1]
IMAGE = "jellyfin/jellyfin:12.4@sha256:fea863d0cd9ec445985d9c75fc6ed64e38a1d2766cf0c250a33d553f4fc1b771"
if os.environ.get("RYOKAN_TEST_JELLYFIN_MIRROR") == "1":
    IMAGE = "mirror.gcr.io/" + IMAGE
ASSEMBLY = "Jellyfin.Plugin.RyokanCompanion"
GUID = "948884d3-3465-4b15-9b4a-3731b4d95cec"


def docker(*args):
    return subprocess.check_output(["docker", *args], text=True).strip()


def fixture_url(container):
    return "http://127.0.0.1:" + docker("port", container, "8096/tcp").rsplit(":", 1)[-1]


def publish_availability(container, media, snapshot):
    # Match the producer's atomic rename. Docker Desktop can serve the previous
    # bind-mounted file briefly after the host has published the new one.
    data = json.dumps(snapshot)
    tmp = media / "counter.tmp"
    tmp.write_text(data)
    tmp.replace(media / ".ryokan-availability.json")
    if os.uname().sysname == "Darwin":
        wait_for(lambda: docker("exec", container, "sh", "-c",
                                "cat /media/.ryokan-availability.json 2>/dev/null || true") == data, 5)


def wait_for(check, seconds=60):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        try:
            result = check()
            if result:
                return result
        except (OSError, AssertionError):
            pass
        time.sleep(.4)
    raise AssertionError("Timed out while waiting for the disposable Jellyfin")


class Jellyfin:
    def __init__(self, base, client="RyokanFixture", device="ryokan-fixture"):
        self.base = base
        self.client = urllib.parse.quote(client)
        self.device = urllib.parse.quote(device)
        self.token = None

    def call(self, route, method="GET", data=None, expected=200, token=None, raw=False):
        authorization = f'MediaBrowser Client="{self.client}", Device="Disposable", DeviceId="{self.device}", Version="1"'
        credential = self.token if token is None else token
        if credential:
            authorization += f', Token="{credential}"'
        request = urllib.request.Request(
            self.base + route, method=method,
            data=json.dumps(data).encode() if data is not None else (b"" if method == "POST" else None),
            headers={"Authorization": authorization, "Content-Type": "application/json"},
        )
        try:
            response = urllib.request.urlopen(request, timeout=10)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            assert response.status == expected, (route, response.status, expected)
            body = response.read()
        return body.decode() if raw else json.loads(body) if body else None

    def setup(self, username, password):
        assert self.call("/System/Info/Public")["Version"] == "12.4.0"
        self.call("/Startup/User")

        self.call("/Startup/User", "POST", {"Name": username, "Password": password}, 204)
        self.call("/Startup/Complete", "POST", expected=204)
        sign_in = self.call("/Users/AuthenticateByName", "POST", {"Username": username, "Pw": password})
        self.token = sign_in["AccessToken"]
        for task in self.call("/ScheduledTasks"):
            if task["Key"] == "PluginUpdates":
                self.call(f"/ScheduledTasks/{task['Id']}/Triggers", "POST", [], 204)
        return sign_in["User"]["Id"]

    def run_task(self, key, seconds=90, status="Completed"):
        task = next(task for task in self.call("/ScheduledTasks") if task["Key"] == key)
        previous = task.get("LastExecutionResult")
        self.call(f"/ScheduledTasks/Running/{task['Id']}", "POST", expected=204)
        def finished():
            current = self.call(f"/ScheduledTasks/{task['Id']}")
            result = current.get("LastExecutionResult")
            return result if current["State"] == "Idle" and result != previous else None

        result = wait_for(finished, seconds)
        assert result["Status"] == status, result
        return result

    def items(self, item_types, **kwargs):
        params = urllib.parse.urlencode({"IncludeItemTypes": item_types, "Recursive": "true", **kwargs})
        return self.call("/Items?" + params)["Items"]


def write_media(root, container, releases):
    media = root / "media"
    docker(
        "exec", container, "/usr/lib/jellyfin-ffmpeg/ffmpeg", "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", "color=c=steelblue:s=320x180:r=8:d=600",
        "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-y", "/media/fixture.mp4",
    )
    docker(
        "exec", container, "/usr/lib/jellyfin-ffmpeg/ffmpeg", "-hide_banner", "-loglevel", "error",
        "-f", "lavfi", "-i", "color=c=steelblue:s=200x300", "-frames:v", "1", "/media/poster.png",
    )
    for release in releases:
        title = release.get("alias") or release["title"].replace(":", " -")
        folder = media / title
        season = folder / "Season 01"
        season.mkdir(parents=True)
        metadata = ET.Element("tvshow")
        ET.SubElement(metadata, "title").text = release["title"]
        ET.SubElement(metadata, "uniqueid", type="AniList").text = str(release["aniListId"])
        ET.ElementTree(metadata).write(folder / "tvshow.nfo", encoding="utf-8")
        match release["aniListId"]:
            case 20918:  # Combined episode spans must survive the migration.
                stem = f"{title} S01E01E02"
                episode = ET.Element("episodedetails")
                ET.SubElement(episode, "title").text = "Combined episode"
                ET.SubElement(episode, "season").text = "1"
                ET.SubElement(episode, "episode").text = "1"
                ET.SubElement(episode, "episodenumberend").text = "2"
                ET.ElementTree(episode).write(season / f"{stem}.nfo", encoding="utf-8")
            case _:
                stem = f"{title} S01E01"
        os.link(media / "fixture.mp4", season / f"{stem}.mp4")
        (season / f"{stem}.en.srt").write_text("1\n00:00:00,000 --> 00:00:02,000\nFixture subtitle\n")
        os.link(media / "poster.png", folder / "poster.png")
    (media / "fixture.mp4").unlink()
    (media / "poster.png").unlink()


def verify(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    username, password = "CompanionFixture", uuid.uuid4().hex
    user = app.setup(username, password)
    print("Jellyfin 12.4.0 fixture authenticated.", flush=True)

    sample = ROOT / "examples/monogatari.json"
    route = json.loads(sample.read_text())["route"]
    write_media(root, container, route + [{"title": "Unrelated Anime", "aniListId": 500000}])
    app.call(
        "/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false",
        "POST",
        {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableInternetProviders": False,
                            "TypeOptions": [{"Type": kind, "MetadataFetchers": [], "ImageFetchers": []}
                                            for kind in ("Series", "Season", "Episode")]}},
        204,
    )
    app.call("/Library/Refresh", "POST", expected=204)
    series = wait_for(lambda: {
        item["Name"]: item["Id"] for item in app.items("Series")
    } if len(app.items("Series")) == len(route) + 1 and len(app.items("Episode")) == len(route) + 1 else None)
    combined = app.items("Episode", ParentId=series["Tsukimonogatari"])[0]
    assert combined["IndexNumber"] == 1 and combined["IndexNumberEnd"] == 2
    watched_release, resume_release = (series[route[index]["title"]] for index in (0, 1))
    watched_episode = app.items("Episode", ParentId=watched_release)[0]["Id"]
    resume_episode = app.items("Episode", ParentId=resume_release)[0]["Id"]
    user_data = lambda item: f"/UserItems/{item}/UserData?userId={user}"
    app.call(f"/UserPlayedItems/{watched_episode}?userId={user}", "POST")
    app.call(user_data(resume_episode), "POST", {"Played": False, "PlaybackPositionTicks": 370000000})

    def state(item):
        data = app.call(user_data(item))
        return data["Played"], data["PlaybackPositionTicks"]

    before = {item: state(item) for item in (watched_episode, resume_episode)}
    assert before == {watched_episode: (True, 0), resume_episode: (False, 370000000)}
    print("Stamped one watched episode and a 37-second resume point before installation.", flush=True)

    plugins = root / "config/plugins"
    plugin_folder = plugins / "RyokanCompanion"
    data_dir = plugins / ASSEMBLY
    data_dir.mkdir(exist_ok=True)
    shutil.copy2(sample, data_dir / "franchise.json")
    if args.legacy:
        app.run_task("RyokanCompanionSync")
        assert [item["Name"] for item in app.items("BoxSet")] == ["Monogatari"]
        docker("stop", container)
        if args.catalog:
            shutil.rmtree(plugin_folder)

    version = None
    if args.catalog:
        if args.legacy:
            docker("start", container)
            app.base = fixture_url(container)
            wait_for(lambda: app.call("/health", raw=True) == "Healthy")
        app.call("/Repositories", "POST", [{"Name": "Ryokan OVA", "Url": args.catalog, "Enabled": True}], 204)
        package = next(item for item in app.call("/Packages")
                       if str(item.get("guid", "")).lower().replace("-", "") == GUID.replace("-", ""))
        assert package["name"] == "Ryokan Companion"
        version = package["versions"][0]["version"]
        query = urllib.parse.urlencode({"assemblyGuid": GUID, "version": version, "repositoryUrl": args.catalog})
        app.call("/Packages/Installed/Ryokan%20Companion?" + query, "POST", expected=204)
    else:
        plugin_folder.mkdir(exist_ok=True)
        shutil.copy2(args.dll, plugin_folder)

    docker("start" if args.legacy and not args.catalog else "restart", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    if version:
        active = next(item for item in app.call("/Plugins") if item["Id"].lower().replace("-", "") == GUID.replace("-", ""))
        assert active["Version"] == version and active["Status"] == "Active", active
        installed = list(plugins.glob(f"*/{ASSEMBLY}.dll"))
        assert len(installed) == 1 and installed[0].read_bytes() == args.dll.read_bytes()

    app.run_task("RyokanCompanionSync")
    assert len(app.items("Series")) == len(route) + 1, "Preparing must not replace the original releases."
    layout = json.loads((data_dir / "native-franchise/layout.json").read_text())
    assert len(layout["Seasons"]) == len(route)
    print("Prepared all named seasons. The original Anime posters are still present.", flush=True)

    # A bad native scan must detach the staged path and leave the original library usable.
    metadata = root / "config" / layout["SeriesPath"].removeprefix("/config/") / "tvshow.nfo"
    original_nfo = metadata.read_text()
    metadata.write_text(original_nfo.replace("<title>Monogatari</title>", "<title>Invalid native title</title>"))
    app.run_task("RyokanCompanionActivate", status="Failed")
    wait_for(lambda: {item["Id"] for item in app.items("Series")} == set(series.values()))
    anime = next(folder for folder in app.call("/Library/VirtualFolders") if folder["Name"] == "Anime")
    assert anime["Locations"] == ["/media"]
    assert not (data_dir / "native-franchise/active").exists()
    assert {item: state(item) for item in before} == before
    if args.legacy:
        assert [item["Name"] for item in app.items("BoxSet")] == ["Monogatari"]
    metadata.write_text(original_nfo)
    print("A failed native scan restored the original library and kept playback state.", flush=True)

    try:
        app.run_task("RyokanCompanionActivate")
    except AssertionError:
        print("Fixture libraries:", [dict(name=f["Name"], paths=f["Locations"]) for f in app.call("/Library/VirtualFolders")], flush=True)
        print("Fixture native series:", [(entry["Name"], entry.get("Path")) for entry in app.items("Series", Fields="Path") if entry["Name"] == "Monogatari"], "expected:", layout["SeriesPath"], flush=True)
        native = next((entry for entry in app.items("Series") if entry["Name"] == "Monogatari"), None)
        if native:
            print("Fixture native children:", len(app.items("Season,Episode", ParentId=native["Id"])), flush=True)
        logs = subprocess.run(["docker", "logs", "--tail", "160", container], text=True, capture_output=True)
        lines = (logs.stdout + logs.stderr).splitlines()
        print("\n".join(line for line in lines if any(word in line for word in ("native-franchise", "Scan Media Library", "NativeFranchise", "invalid")))[-7000:], flush=True)
        raise
    series_now = {item["Name"]: item for item in app.items("Series")}
    assert set(series_now) == {"Monogatari", "Unrelated Anime"}, list(series_now)
    anime = next(folder for folder in app.call("/Library/VirtualFolders") if folder["Name"] == "Anime")
    assert {item["Name"] for item in app.items("Series", ParentId=anime["ItemId"])} == set(series_now)
    assert series_now["Unrelated Anime"]["Id"] == series["Unrelated Anime"]
    assert not app.items("BoxSet"), "Monogatari must be a Series in Anime."
    native_id = series_now["Monogatari"]["Id"]
    assert series_now["Monogatari"]["ImageTags"].get("Primary")
    native_seasons = sorted(app.items("Season", ParentId=native_id), key=lambda item: item["IndexNumber"])
    assert [item["Name"] for item in native_seasons] == [release["title"] for release in route]
    combined_season = next(season for season in native_seasons if season["Name"] == "Tsukimonogatari")
    combined = app.items("Episode", ParentId=combined_season["Id"])[0]
    assert combined["IndexNumber"] == 1 and combined["IndexNumberEnd"] == 2
    watched_native_id = app.items("Episode", ParentId=native_seasons[0]["Id"])[0]["Id"]
    resume_release = native_seasons[1]["Id"]
    resume_native_id = app.items("Episode", ParentId=resume_release)[0]["Id"]
    assert watched_native_id != watched_episode and resume_native_id != resume_episode
    assert state(watched_native_id) == before[watched_episode] and state(resume_native_id) == before[resume_episode]
    for season in layout["Seasons"]:
        for video in season["Videos"]:
            target = root/"config"/video["TargetPath"].removeprefix("/config/")
            assert target.is_symlink() and os.readlink(target) == video["SourcePath"]
            assert (root / video["SourcePath"].lstrip("/")).is_file()
            assert target.with_suffix(".en.srt").is_symlink(), target
    print("One native series, 14 named seasons, original file links, and saved progress verified.", flush=True)

    # A retry must leave playback after the cutover alone.
    app.call(user_data(resume_native_id), "POST", {"Played": False, "PlaybackPositionTicks": 410000000})
    app.run_task("RyokanCompanionActivate")
    assert state(resume_native_id) == (False, 410000000)
    app.call(user_data(resume_native_id), "POST", {"Played": False, "PlaybackPositionTicks": 370000000})

    details = f"/RyokanCompanion/Guide/{native_id}"
    app.call(details, expected=401, token="")
    guide = app.call(details)
    assert [step["itemId"].replace("-", "") for step in guide["route"]] == [item["Id"] for item in native_seasons]
    assert guide["route"][1]["format"] == "Movie" and guide["route"][1]["relation"] == "Prequel to Bakemonogatari"
    assert guide["route"][12]["format"] == "OVA"
    assert guide["route"][0]["watched"] is True
    counter = f"/RyokanCompanion/Counter/{watched_native_id}"
    assert app.call(counter)["remaining"] == 14
    assert app.call(f"/RyokanCompanion/Counter/{combined['Id']}")["remaining"] == 2
    movie = app.call(f"/RyokanCompanion/Counter/{resume_native_id}")
    assert movie["total"] == 1 and movie["afterSeason"]["title"]
    assert movie["afterSeason"] == guide["afterSeason"] == guide["route"][1]["afterSeason"]
    next_step = guide["playback"]["next"]
    assert uuid.UUID(next_step["itemId"]) == uuid.UUID(resume_native_id) and next_step["positionTicks"] == 370000000
    assert guide["optionalBranches"][0]["releases"][0]["itemId"] is None
    denied_name, denied_password = "NoAnimeLibrary", uuid.uuid4().hex
    denied = app.call("/Users/New", "POST", {"Name": denied_name, "Password": denied_password})
    policy = denied["Policy"]
    policy.update({"EnableAllFolders": False, "EnabledFolders": []})
    app.call(f"/Users/{denied['Id']}/Policy", "POST", policy, 204)
    denied_sign_in = app.call("/Users/AuthenticateByName", "POST", {"Username": denied_name, "Pw": denied_password}, token="")
    app.call(details, expected=404, token=denied_sign_in["AccessToken"])
    app.call(counter, expected=204, token=denied_sign_in["AccessToken"])
    app.call(details + "/Play", "POST", expected=404, token=denied_sign_in["AccessToken"])
    app.call(details + "/Play", "POST", expected=401, token="")
    print("Native watch guide, format labels, optional branch and viewer permissions verified.", flush=True)

    if args.playwright:
        assert args.watchguard, "Provide WatchGuard for the coexistence check."
        settings = root / "browser.json"
        settings.write_text(json.dumps({
            "base": app.base, "username": username, "password": password, "seriesId": native_id,
            "watchedEpisodeId": watched_native_id, "resumeEpisodeId": resume_native_id,
            "resumeReleaseId": resume_release, "nextFilmId": app.items("Episode", ParentId=native_seasons[2]["Id"])[0]["Id"],
            "playwright": str(args.playwright.resolve()),
            "output": str(args.output.resolve()) if args.output else None,
        }))
        settings.chmod(0o600)
        subprocess.run(["node", str(ROOT / "tests/browser.cjs"), str(settings)], check=True)

    # The browser played the episode. Record current progress before testing the next scan.
    resume_before_scan = state(resume_native_id)
    # A source addition must remain discoverable even though the pilot has a saved layout.
    source = root / layout["Seasons"][0]["Videos"][0]["SourcePath"].lstrip("/")
    extra = source.with_name("Bakemonogatari S01E02.mp4")
    os.link(source, extra)
    app.run_task("RefreshLibrary")
    releases = {item["Name"]: item for item in app.items("Series")}
    assert set(releases) == {"Monogatari", "Bakemonogatari", "Unrelated Anime"}
    assert any(item["IndexNumber"] == 2 for item in app.items("Episode", ParentId=releases["Bakemonogatari"]["Id"]))
    assert state(resume_native_id) == resume_before_scan
    print("A new episode outside the saved layout stayed visible in Anime.", flush=True)


def main(check_fixture=verify, install_current=False):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dll", type=Path)
    parser.add_argument("--catalog", help="Install through Jellyfin and compare with the local DLL")
    parser.add_argument("--legacy", type=Path, help="Test the upgrade from a 0.1 collection")
    parser.add_argument("--watchguard", type=Path)
    parser.add_argument("--scan-gate", type=Path, help="Disposable server scan barrier for handoff tests")
    parser.add_argument("--playwright", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if args.output:
        args.output.mkdir(parents=True, exist_ok=True)
    name = "ryokan-franchise-test-" + uuid.uuid4().hex[:10]
    with tempfile.TemporaryDirectory(prefix="ryokan-franchise-test-") as temporary:
        root = Path(temporary).resolve()
        for folder in ("config/plugins", "cache", "media"):
            (root / folder).mkdir(parents=True, exist_ok=True)
        for plugin_name, dll in (("WatchGuard", args.watchguard), ("RyokanScanGate", args.scan_gate),
                                 ("RyokanCompanion", args.dll if install_current else args.legacy)):
            if dll:
                plugin = root / "config/plugins" / plugin_name
                plugin.mkdir()
                shutil.copy2(dll, plugin)
        try:
            identity = ["--user", f"{os.getuid()}:{os.getgid()}"] if os.uname().sysname == "Linux" else []
            docker("run", "-d", "--name", name, *identity, "-p", "127.0.0.1::8096",
                   "-v", f"{root}/config:/config", "-v", f"{root}/cache:/cache", "-v", f"{root}/media:/media", IMAGE)
            check_fixture(args, root, name, fixture_url(name))
        finally:
            subprocess.run(["docker", "rm", "-f", name], stdout=subprocess.DEVNULL, check=False)


if __name__ == "__main__":
    main()
