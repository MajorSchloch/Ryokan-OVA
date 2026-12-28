"""Verify late episode titles with a standalone show and a grouped sequel."""
import json
import os
import uuid
import xml.etree.ElementTree as ET
from xml.sax.saxutils import escape

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, Jellyfin, docker, fixture_url, main, wait_for, write_media


SINGLE_ID = 930203
SINGLE_NAME = "Northern Lights"
SINGLE_TITLES = {7: "The Letter", 8: "North & South", 9: "A Visitor", 10: "Before Dawn", 11: "The Return"}


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    admin = app.setup("FixtureAdmin", uuid.uuid4().hex)
    viewer = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": uuid.uuid4().hex})["Id"]
    first = release(930201, "River Crossing")
    sequel = release(930202, "Further Afield", "tv", "sequel", first["aniListId"])
    sequel["episodes"] = 4
    single = release(SINGLE_ID, SINGLE_NAME)
    parts = [first, sequel]
    guide = group(first["aniListId"], "The Journey", [{"title": "Releases", "releases": parts}], parts)
    media = root / "media"
    write_media(root, container, [*parts, single])
    (media / ".ryokan-franchises.json").write_text(json.dumps({
        "schemaVersion": 1, "franchises": [guide], "retirementRevision": 0, "retirements": [],
    }))

    def sidecar(part, number, title, provider=None):
        season = media / part["alias"] / "Season 01"
        video = season / f"{part['alias']} S01E{number:02}.mp4"
        if not video.exists():
            os.link(season / f"{part['alias']} S01E01.mp4", video)
        marker = f"<!-- Ryokan episode title {provider} {number} -->\n" if provider else ""
        video.with_suffix(".nfo").write_text(
            '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>\n'
            f'{marker}<episodedetails>\n  <title>{escape(title)}</title>\n'
            f'  <showtitle>{escape(part["title"])}</showtitle>\n'
            f'  <season>1</season>\n  <episode>{number}</episode>\n  <aired>-</aired>\n</episodedetails>\n'
        )

    for number in SINGLE_TITLES:
        sidecar(single, number, f"Episode {number}")
    for number in range(1, 5):
        sidecar(sequel, number, "My own name" if number == 2 else f"Episode {number}")
    config = f"/Plugins/{GUID}/Configuration"
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=False), 204)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    for task in ("RefreshLibrary", PREPARE, ACTIVATE):
        app.run_task(task)

    def episodes():
        items = app.items("Episode")
        by_slot = {(e["SeriesName"], e["ParentIndexNumber"], e["IndexNumber"]): (e["Id"], e["Name"])
                   for e in items}
        assert len(by_slot) == len(items)
        return by_slot

    before = episodes()
    expected = before.copy()
    for n, title in SINGLE_TITLES.items():
        slot = (SINGLE_NAME, 1, n)
        assert before[slot][1] == f"Episode {n}"
        expected[slot] = (before[slot][0], title)
    assert [before["The Journey", 2, n][1] for n in range(1, 5)] == [
        "Episode 1", "My own name", "Episode 3", "Episode 4"]
    locked = before["The Journey", 2, 3][0]
    item = app.call(f"/Items/{locked}?userId={admin}")
    app.call(f"/Items/{locked}", "POST", dict(item, LockData=True), 204)
    assert app.call(f"/Items/{locked}?userId={admin}")["LockData"]
    target = before["The Journey", 2, 1][0]
    expected["The Journey", 2, 1] = (target, "Return & Reunion")
    watched = before[SINGLE_NAME, 1, 7][0]
    app.call(f"/UserPlayedItems/{watched}?userId={admin}", "POST")
    app.call(f"/UserItems/{target}/UserData?userId={viewer}", "POST",
             {"PlaybackPositionTicks": 370000000, "IsFavorite": True})

    def progress():
        saved = []
        for episode, user in ((watched, admin), (target, viewer)):
            data = app.call(f"/UserItems/{episode}/UserData?userId={user}")
            saved.append((data["Played"], data["PlaybackPositionTicks"], data["IsFavorite"], data["PlayCount"]))
        return saved

    saved = progress()
    assert saved[0][0] and saved[1][:3] == (False, 370000000, True)
    native = root / "config/plugins" / ASSEMBLY / "native-franchise"
    registry = native / "library-groups.json"
    original = registry.read_bytes()
    layout = json.loads(original)["groups"][0]["layout"]
    folder = root / layout["seriesPath"].lstrip("/") / "Season 02"
    updated = folder / "S02E01.nfo"
    untouched = {file: file.read_bytes() for file in folder.glob("*.nfo") if file != updated}

    # Simulate names arriving offline. Start a viewer before enabling sync.
    docker("stop", container)
    for n, title in SINGLE_TITLES.items():
        sidecar(single, n, title, SINGLE_ID)
    sidecar(sequel, 1, "Return & Reunion", sequel["aniListId"])
    sidecar(sequel, 2, "Ignore a meaningful name", sequel["aniListId"])
    sidecar(sequel, 3, "Ignore a locked name", sequel["aniListId"])
    sidecar(sequel, 4, "Ignore mismatched identity", first["aniListId"])
    docker("start", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    session = {"ItemId": target, "PlaySessionId": uuid.uuid4().hex, "PositionTicks": 0}
    old_nfo = updated.read_bytes()
    app.call("/Sessions/Playing", "POST", session, 204)
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=True), 204)
    # Wake the worker even if the first startup check has already run.
    app.run_task("RefreshLibrary")

    def completed(previous=None):
        report = app.call("/RyokanCompanion/Health")
        return (report["status"] == "Checked" and not report["running"]
                and report["lastFullCheck"] != previous and report["lastFullCheck"])

    def verify():
        current = episodes()
        assert current == expected, [key for key, value in expected.items() if current.get(key) != value]
        assert progress() == saved and registry.read_bytes() == original
        assert all(file.read_bytes() == contents for file, contents in untouched.items())
        xml = ET.parse(updated)
        assert xml.findtext("title") == "Return & Reunion" and xml.findtext("season") == "2"

    def report():
        return app.call("/RyokanCompanion/Health")

    wait_for(lambda: any(i["kind"] == "Playback" and i["work"] == "Episode details" and not i["review"]
                         for i in report()["issues"]), 60)
    assert updated.read_bytes() == old_nfo and episodes()["The Journey", 2, 1] == (target, "Episode 1")
    # Work in other series remains independent of this viewer.
    for n, title in SINGLE_TITLES.items():
        assert episodes()[SINGLE_NAME, 1, n][1] == title
    app.call("/Sessions/Playing/Stopped", "POST", dict(session, PositionTicks=650_000_000), 204)
    wait_for(lambda: episodes() == expected and not report()["issues"], 45)
    assert any(c["kind"] == "Title" and c["title"] == "The Journey" for c in report()["recentChanges"])
    assert app.call(f"/UserItems/{target}/UserData?userId={admin}")["PlaybackPositionTicks"] == 650_000_000
    check = wait_for(completed, 120)
    verify()
    stamp = updated.stat().st_mtime_ns
    app.run_task("RefreshLibrary")
    wait_for(lambda: completed(check), 120)
    verify()
    assert updated.stat().st_mtime_ns == stamp
    print("Verified late titles for standalone E7–11 and a grouped sequel, protected names, IDs and viewer progress.")


if __name__ == "__main__":
    main(run, install_current=True)
