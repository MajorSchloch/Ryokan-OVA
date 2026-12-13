"""Verify the same exported route in Jellyfin Web, Next Up and native TV queues."""
import json
import os
import uuid
from urllib.parse import urlencode
from urllib.request import Request, urlopen
import xml.etree.ElementTree as ET

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, Jellyfin, docker, fixture_url, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    uid = app.setup("FixtureAdmin", uuid.uuid4().hex)
    password = uuid.uuid4().hex
    second = app.call("/Users/New", "POST", {"Name": "SecondViewer", "Password": password})["Id"]
    viewer = Jellyfin(base)
    viewer.token = viewer.call("/Users/AuthenticateByName", "POST", {"Username": "SecondViewer", "Pw": password})["AccessToken"]
    tv, bonus, origins, gemini = parts = [
        release(2025, "Darker than Black"), release(4182, "Beneath Cherry Blossoms", "special", "sequel", 2025),
        release(7338, "Origins", "special", "sequel", 2025), release(6573, "Gemini", "tv", "sequel", 7338)]
    for item, count in zip(parts, [25, 1, 4, 12]):
        item["episodes"] = count
    write_media(root, container, parts)
    bonus_nfo = root / "media" / bonus["alias"] / "tvshow.nfo"
    doc = ET.parse(bonus_nfo)
    ET.SubElement(doc.getroot(), "tag").text = "Parody"
    doc.write(bonus_nfo, encoding="utf-8")
    for part in parts:
        folder = root / "media" / part["alias"] / "Season 01"
        first, = folder.glob("*.mp4")
        for number in range(2, part["episodes"] + 1):
            os.link(first, folder / first.name.replace("E01", f"E{number:02}"))
    guide = group(2025, "Darker than Black", [{"title": "All releases", "releases": parts}], [tv, origins, gemini])
    guide["optionalBranches"] = [{"title": "Optional on this route", "releases": [bonus]}]
    def publish():
        target = root / "media/.ryokan-franchises.json"
        temporary = target.with_suffix(".tmp")
        temporary.write_text(json.dumps({"schemaVersion": 1, "franchises": [guide]}))
        temporary.replace(target)
    publish()
    config_url = f"/Plugins/{GUID}/Configuration"
    config = app.call(config_url)
    def set_config(**fields):
        config.update(fields)
        app.call(config_url, "POST", config, 204)
    set_config(EnableAutomaticUpdates=False)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": kind, "MetadataFetchers": [], "ImageFetchers": []} for kind in ("Series", "Season", "Episode")]}}, 204)
    app.run_task("RefreshLibrary")
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    series, = app.items("Series")
    sid = series["Id"]
    def episodes():
        return {(item["ParentIndexNumber"], item["IndexNumber"]): item["Id"] for item in app.items("Episode", ParentId=sid)}
    def extras():
        return viewer.call(f"/Items/{sid}/SpecialFeatures?userId={second}")
    def current_guide():
        return viewer.call(f"/RyokanCompanion/Guide/{sid}")
    def data(user, item, values=None):
        url = f"/UserItems/{item}/UserData?userId={user}"
        if values is not None:
            app.call(url, "POST", values)
        raw = app.call(url)
        return {key: raw.get(key) for key in ("Played", "PlaybackPositionTicks", "PlayCount", "LastPlayedDate", "IsFavorite")}
    prior = episodes()
    assert len(prior) == 42 and not extras()
    old = prior[2, 1]
    app.call(f"/UserPlayedItems/{old}?userId={uid}", "POST")
    saved = {uid: data(uid, old), second: data(second, old, {"PlaybackPositionTicks": 370000000, "IsFavorite": True})}
    for n in range(1, 26):
        viewer.call(f"/UserPlayedItems/{prior[1,n]}?userId={second}", "POST")
    native = root / "config/plugins" / ASSEMBLY / "native-franchise"
    # An incomplete required release must hold the optional migration.
    origins["episodes"] = 5
    publish()
    set_config(EnableAutomaticUpdates=True, NativeWatchOrderFranchiseIds=[guide["franchiseId"]])
    app.run_task("RefreshLibrary")
    wait_for(lambda: "incomplete" in (native / "automatic-review.json").read_text(), 100)
    assert len(episodes()) == 42 and not extras() and current_guide()["nativeTvNote"]
    assert current_guide()["optionalBeforeNext"] == []
    origins["episodes"] = 4
    guide["curatedReleaseOrder"] = True
    bonus["optional"] = True
    publish()
    app.run_task("RefreshLibrary")
    def settled(count):
        return (not (native / "native-tv-pending.json").exists()) and len(episodes()) == count
    wait_for(lambda: settled(41), 120)
    optional, = extras()
    extra = optional["Id"]
    stream = Request(f"{base}/Videos/{extra}/stream?static=true",
                     headers={"Authorization": f'MediaBrowser Token="{viewer.token}"', "Range": "bytes=0-31"})
    with urlopen(stream, timeout=10) as response:
        assert response.status == 206 and b"ftyp" in response.read(32)
    assert extra != old and episodes() == {slot: id for slot, id in prior.items() if slot != (2, 1)}
    assert "Parody" in app.items("Video", Ids=extra, Fields="Tags")[0]["Tags"]
    assert all(data(user, extra) == record for user, record in saved.items())
    result = current_guide()
    assert [item["releaseId"] for item in result["route"]] == [part["aniListId"] for part in guide["route"]]
    assert result["optionalBranches"][0]["releases"][0]["itemId"].replace("-", "") == extra and not result["nativeTvNote"]
    assert result["playback"]["next"]["itemId"].replace("-", "") == prior[3,1]
    choice, = result["optionalBeforeNext"]
    assert choice["itemId"].replace("-", "") == extra and choice["title"] == bonus["title"]
    assert choice["runtimeTicks"] > 0 and result["nextRelease"]["title"] == origins["title"]
    def next_up(home=False):
        options = {"userId": second, "limit": 100}
        if not home: options["seriesId"] = sid
        return [item["Id"] for item in viewer.call("/Shows/NextUp?" + urlencode(options))["Items"] if item.get("SeriesId") == sid]
    def queue(**options):
        return [item["Id"] for item in viewer.call(f"/Shows/{sid}/Episodes?" + urlencode(dict(userId=second, **options)))["Items"]]
    sequence = [prior[1,25], *(prior[3,n] for n in range(1,5)), prior[4,1]]
    assert queue(startItemId=sequence[0], isMissing="false", limit=150)[:6] == sequence
    assert queue(sortBy="SortName") == [id for slot, id in sorted(prior.items()) if slot != (2,1)]
    for played, expected in zip(sequence, sequence[1:]):
        adjacent = queue(adjacentTo=played, limit=3)
        assert adjacent[adjacent.index(played) + 1] == expected
        assert next_up() == next_up(home=True) == [expected]
        viewer.call(f"/UserPlayedItems/{expected}?userId={second}", "POST")
    for n in range(2, 13):
        viewer.call(f"/UserPlayedItems/{prior[4,n]}?userId={second}", "POST")
    assert next_up() == next_up(home=True) == []
    assert current_guide()["optionalBeforeNext"] == []
    app.run_task("RefreshLibrary")
    assert settled(41) and extras()[0]["Id"] == extra and data(second, extra) == saved[second]
    assert "Parody" in app.items("Video", Ids=extra, Fields="Tags")[0]["Tags"]
    print("Native Next Up, Android TV, Swiftfin and the Ryokan route agreed from episode 25 through Origins 1–4 to Gemini.", flush=True)
    docker("restart", container)
    app.base = viewer.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    assert settled(41) and extras()[0]["Id"] == extra and data(second, extra) == saved[second]
    # Editing the source route promotes the bonus back to its original episode.
    bonus.pop("optional")
    guide["route"] = parts
    guide["optionalBranches"] = []
    updated = data(second, extra, {"PlaybackPositionTicks": 580000000, "IsFavorite": True})
    publish()
    app.run_task("RefreshLibrary")
    wait_for(lambda: settled(42) and not extras(), 120)
    assert episodes() == prior and data(second, old) == updated and data(uid, old) == saved[uid]
    result = current_guide()
    assert [item["releaseId"] for item in result["route"]] == [part["aniListId"] for part in parts] and not result["nativeTvNote"]
    print("Promoting the bonus in Ryokan restored the same episode ID and both viewers’ latest progress.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
