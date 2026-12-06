"""Exercise one collection against a disposable Jellyfin 12.4.0 server."""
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
ASSEMBLY = "Jellyfin.Plugin.RyokanCompanion"
GUID = "948884d3-3465-4b15-9b4a-3731b4d95cec"


def docker(*args):
    return subprocess.check_output(["docker", *args], text=True).strip()


def fixture_url(container):
    return "http://127.0.0.1:" + docker("port", container, "8096/tcp").rsplit(":", 1)[-1]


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
    def __init__(self, base):
        self.base = base
        self.token = None

    def call(self, route, method="GET", data=None, expected=200, token=None, raw=False):
        authorization = 'MediaBrowser Client="RyokanFixture", Device="Disposable", DeviceId="ryokan-fixture", Version="1"'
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

    def sync_collection(self):
        task = next(task for task in self.call("/ScheduledTasks") if task["Key"] == "RyokanCompanionSync")
        self.call(f"/ScheduledTasks/Running/{task['Id']}", "POST", expected=204)
        wait_for(lambda: self.call(f"/ScheduledTasks/{task['Id']}")["State"] == "Idle")
        result = self.call(f"/ScheduledTasks/{task['Id']}")["LastExecutionResult"]
        assert result["Status"] == "Completed", result.get("ErrorMessage")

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
    for release in releases:
        title = release["title"].replace(":", " -")
        folder = media / title
        season = folder / "Season 01"
        season.mkdir(parents=True)
        metadata = ET.Element("tvshow")
        ET.SubElement(metadata, "title").text = release["title"]
        ET.SubElement(metadata, "uniqueid", type="AniList").text = str(release["aniListId"])
        ET.ElementTree(metadata).write(folder / "tvshow.nfo", encoding="utf-8")
        os.link(media / "fixture.mp4", season / f"{title} S01E01.mp4")
    (media / "fixture.mp4").unlink()


def verify(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    username, password = "CompanionFixture", uuid.uuid4().hex
    user = app.setup(username, password)
    print("Jellyfin 12.4.0 fixture authenticated.", flush=True)

    sample = ROOT / "examples/monogatari.json"
    route = json.loads(sample.read_text())["route"]
    write_media(root, container, route)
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
    } if len(app.items("Series")) == len(route) and len(app.items("Episode")) == len(route) else None)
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
    version = None
    if args.catalog:
        app.call("/Repositories", "POST", [{"Name": "Ryokan OVA", "Url": args.catalog, "Enabled": True}], 204)
        package = next(item for item in app.call("/Packages")
                       if str(item.get("guid", "")).lower().replace("-", "") == GUID.replace("-", ""))
        assert package["name"] == "Ryokan Companion"
        version = package["versions"][0]["version"]
        query = urllib.parse.urlencode({"assemblyGuid": GUID, "version": version, "repositoryUrl": args.catalog})
        app.call("/Packages/Installed/Ryokan%20Companion?" + query, "POST", expected=204)
        print(f"Installed Ryokan Companion {version} from the catalog.", flush=True)
    else:
        (plugins / "RyokanCompanion").mkdir()
        shutil.copy2(args.dll, plugins / "RyokanCompanion")
    (plugins / ASSEMBLY).mkdir(exist_ok=True)
    shutil.copy2(sample, plugins / ASSEMBLY / "franchise.json")
    docker("restart", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    if version:
        active = next(item for item in app.call("/Plugins") if item["Id"].lower().replace("-", "") == GUID.replace("-", ""))
        assert active["Version"] == version and active["Status"] == "Active", active
        installed = list(plugins.glob(f"*/{ASSEMBLY}.dll"))
        assert len(installed) == 1 and installed[0].read_bytes() == args.dll.read_bytes()
    app.sync_collection()
    collection = app.items("BoxSet")
    assert len(collection) == 1 and collection[0]["Name"] == "Monogatari", collection
    collection_id = collection[0]["Id"]
    app.sync_collection()
    assert [item["Id"] for item in app.items("BoxSet")] == [collection_id]

    details = f"/RyokanCompanion/Guide/{collection_id}"
    app.call(details, expected=401, token="")
    guide = app.call(details)
    assert [step["itemId"].replace("-", "") for step in guide["route"]] == [series[r["title"]] for r in route]
    assert guide["route"][1]["format"] == "Movie" and guide["route"][1]["relation"] == "Prequel to Bakemonogatari"
    assert guide["route"][12]["format"] == "OVA"
    assert guide["route"][0]["watched"] is True
    assert guide["optionalBranches"][0]["releases"][0]["itemId"] is None
    assert {item: state(item) for item in before} == before
    denied_name, denied_password = "NoAnimeLibrary", uuid.uuid4().hex
    denied = app.call("/Users/New", "POST", {"Name": denied_name, "Password": denied_password})
    policy = denied["Policy"]
    policy.update({"EnableAllFolders": False, "EnabledFolders": []})
    app.call(f"/Users/{denied['Id']}/Policy", "POST", policy, 204)
    denied_sign_in = app.call("/Users/AuthenticateByName", "POST", {"Username": denied_name, "Pw": denied_password}, token="")
    app.call(details, expected=404, token=denied_sign_in["AccessToken"])
    print("One collection after two syncs. All 14 links, formats, optional branch and playback state verified.", flush=True)

    if args.playwright:
        assert args.watchguard, "Provide WatchGuard for the coexistence check."
        settings = root / "browser.json"
        settings.write_text(json.dumps({
            "base": app.base, "username": username, "password": password, "collectionId": collection_id,
            "watchedEpisodeId": watched_episode, "resumeEpisodeId": resume_episode,
            "resumeReleaseId": resume_release, "playwright": str(args.playwright.resolve()),
            "output": str(args.output.resolve()) if args.output else None,
        }))
        settings.chmod(0o600)
        subprocess.run(["node", str(ROOT / "tests/browser.cjs"), str(settings)], check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("dll", type=Path)
    parser.add_argument("--catalog", help="Install through Jellyfin and compare with the local DLL")
    parser.add_argument("--watchguard", type=Path)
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
        if args.watchguard:
            plugin = root / "config/plugins/WatchGuard"
            plugin.mkdir()
            shutil.copy2(args.watchguard, plugin)
        try:
            docker("run", "-d", "--name", name, "-p", "127.0.0.1::8096",
                   "-v", f"{root}/config:/config", "-v", f"{root}/cache:/cache", "-v", f"{root}/media:/media", IMAGE)
            verify(args, root, name, fixture_url(name))
        finally:
            subprocess.run(["docker", "rm", "-f", name], stdout=subprocess.DEVNULL, check=False)


if __name__ == "__main__":
    main()
