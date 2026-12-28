"""Verify native watch order after an index edit without altering playback or metadata."""
import json
import os
import uuid

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, Jellyfin, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    admin = app.setup("Admin", uuid.uuid4().hex)
    other = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": uuid.uuid4().hex})["Id"]
    app.call("/Auth/Keys?app=Fixture", "POST", expected=204)
    key, = [item["AccessToken"] for item in app.call("/Auth/Keys")["Items"] if item["AppName"] == "Fixture"]
    first = release(571001, "Forest")
    second = release(571002, "Meadow", "tv", "sequel", first["aniListId"])
    first["episodes"], second["episodes"] = 2, 1
    parts = [first, second]
    guide = group(first["aniListId"], "Journey", [{"title": "Arcs", "releases": parts}], parts)
    guide["curatedReleaseOrder"] = True
    media = root / "media"
    write_media(root, container, parts)
    folder = media / first["alias"] / "Season 01"
    os.link(next(folder.glob("*.mp4")), folder / "Forest S01E02.mp4")
    for part in parts:
        for index in range(1, part["episodes"] + 1):
            title = part["alias"]
            nfo = media / title / "Season 01" / f"{title} S01E{index:02}.nfo"
            nfo.write_text(f"<episodedetails><title>{title}</title><season>1</season>"
                           f"<episode>{index}</episode></episodedetails>")
    catalog = media / ".ryokan-franchises.json"
    catalog.write_text(json.dumps({"schemaVersion": 1, "franchises": [guide],
                                   "retirementRevision": 0, "retirements": []}))
    config = f"/Plugins/{GUID}/Configuration"
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=False), 204)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    app.run_task("RefreshLibrary")
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    series, = app.items("Series")
    sid = series["Id"]
    expected = [e["Id"] for e in sorted(app.items("Episode", ParentId=sid),
                                        key=lambda e: (e["ParentIndexNumber"], e["IndexNumber"]))]
    one, two, three = expected
    app.call(f"/UserPlayedItems/{one}?userId={admin}", "POST")
    app.call(f"/UserItems/{one}/UserData?userId={other}", "POST",
             {"PlaybackPositionTicks": 370000000, "IsFavorite": True})

    def snapshot():
        return [app.call(f"/UserItems/{item}/UserData?userId={user}") for item in expected for user in (admin, other)]

    def queue(query="sortBy=SortName&isMissing=false"):
        return [e["Id"] for e in app.call(f"/Shows/{sid}/Episodes?userId={admin}&" + query)["Items"]]

    def next_up(user, query=""):
        return [e["Id"] for e in app.call(f"/Shows/NextUp?userId={user}" + query)["Items"]]

    def item(current):
        return app.call(f"/Items/{current}?userId={admin}")

    def edit(current, **fields):
        app.call(f"/Items/{current}", "POST", dict(item(current), **fields), 204)

    def verify():
        assert queue() == expected
        assert queue("startItemId=" + one) == expected
        assert queue("adjacentTo=" + two) == expected
        assert next_up(admin) == next_up(admin, "&seriesId=" + sid) == [two]
        assert next_up(other, "&seriesId=" + sid) == [one]
        assert app.call(f"/RyokanCompanion/Guide/{sid}")["playback"]["next"]["itemId"].replace("-", "") == two
        assert snapshot() == original
        assert app.call("/RyokanCompanion/Decisions", token=key) == []

    def checked(previous=None):
        value = app.call("/RyokanCompanion/Health")
        return value if value["status"] == "Checked" and value["lastFullCheck"] != previous else None

    original = snapshot()
    verify()
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=True), 204)
    app.run_task("RefreshLibrary")
    baseline = wait_for(checked)
    path, = (root / "config/plugins" / ASSEMBLY / "native-franchise/library").rglob("S01E01.nfo")
    original_sidecar = path.read_bytes()
    # Simulate a bad index refresh. Jellyfin's editor also writes its own
    # local NFO, so put the original generated slot back before the audit.
    edit(one, IndexNumber=3, Name="Personal title")
    path.write_bytes(original_sidecar)
    assert queue() == [two, one, three]
    assert next_up(admin) == [three]
    result = wait_for(lambda: checked(baseline["lastFullCheck"]), 35)
    assert not result["issues"], result
    assert item(one)["IndexNumber"] == 1
    assert item(one)["Name"] == "Personal title"
    assert [(c["title"], c["count"]) for c in result["recentChanges"] if c["kind"] == "Position"] == [("Journey", 1)]
    verify()

    def held():
        status = checked()
        return status and any(problem["kind"] == "WatchOrder" for problem in status["issues"])

    # No guesses about a user's lock, a competing episode or an edited NFO.
    # Clearing the ambiguity should recover without a manual synchronization.
    def attempt(number, *, locked=False, conflicting=False):
        edit(one, IndexNumber=number, LockData=locked)
        path.write_bytes(original_sidecar.replace(b"<episode>1", b"<episode>3") if conflicting else original_sidecar)
        wait_for(held, 35)
        assert item(one)["IndexNumber"] == number
        assert app.call("/RyokanCompanion/Decisions", token=key) == []
        edit(one, IndexNumber=3, LockData=False)
        path.write_bytes(original_sidecar)
        wait_for(lambda: item(one)["IndexNumber"] == 1 and checked() and not held(), 35)
        verify()

    attempt(3, locked=True)
    attempt(2)
    attempt(3, conflicting=True)
    # A full scan is idempotent and keeps both users' original progress.
    app.run_task("RefreshLibrary")
    verify()
    # A new source episode and an existing bad index can arrive together.
    # Staging the import first would reject its unchanged older sibling.
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=False), 204)
    second["episodes"] = 2
    new_folder = media / second["alias"] / "Season 01"
    os.link(next(new_folder.glob("*.mp4")), new_folder / "Meadow S01E02.mp4")
    catalog.write_text(json.dumps({"schemaVersion": 1, "franchises": [guide],
                                   "retirementRevision": 0, "retirements": []}))
    app.run_task("RefreshLibrary")
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=True), 204)
    edit(one, IndexNumber=3)
    path.write_bytes(original_sidecar)
    wait_for(lambda: len(queue()) == 4, 90)
    wait_for(lambda: any(c["kind"] == "Added" and c["count"] == 1
                         for c in app.call("/RyokanCompanion/Health")["recentChanges"]))
    after = queue()
    assert after[:3] == expected and len(set(after)) == 4
    assert (item(after[3])["ParentIndexNumber"], item(after[3])["IndexNumber"]) == (2, 2)
    assert next_up(admin) == [two] and snapshot() == original
    assert app.call("/RyokanCompanion/Decisions", token=key) == []
    print("Verified simultaneous source addition and index repair.", flush=True)
    print("Verified native order repair, protected conflicts, automatic retry and both viewers' playback.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
