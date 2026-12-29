"""Unattended recovery on a disposable Jellyfin. No repair tasks after enrollment."""
import json
import os
import time
import uuid
from urllib.request import Request, urlopen

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, Jellyfin, docker, fixture_url, main, wait_for, write_media


def run(args, root, container, base):
    assert args.scan_gate
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy", 240)
    first = app.setup("FixtureAdmin", uuid.uuid4().hex)
    second = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": uuid.uuid4().hex})["Id"]
    story = release(941001, "Journey")
    sequel = release(941002, "Arrival", "tv", "sequel", story["aniListId"])
    parts = [story, sequel]
    media = root / "media"
    native = root / "config/plugins" / ASSEMBLY / "native-franchise"
    registry = native / "library-groups.json"
    catalog = media / ".ryokan-franchises.json"
    gate = root / "config/cutover-test"
    gate.mkdir()

    def publish():
        guide = group(story["aniListId"], "Voyages", [{"title": "Releases", "releases": parts}], parts[:2])
        temp = catalog.with_suffix(".tmp")
        temp.write_text(json.dumps({"schemaVersion": 1, "franchises": [guide],
                                    "retirementRevision": 0, "retirements": []}))
        temp.replace(catalog)

    def notify(*paths):
        changes = [{"Path": "/" + path.relative_to(root).as_posix(), "UpdateType": "Created"} for path in paths]
        app.call("/Library/Media/Updated", "POST", {"Updates": changes}, 204)

    def health():
        return app.call("/RyokanCompanion/Health")

    def progress(item, user):
        data = app.call(f"/UserItems/{item}/UserData?userId={user}")
        return {k: data.get(k) for k in ("Played", "PlaybackPositionTicks", "PlayCount", "LastPlayedDate", "IsFavorite")}

    def slots():
        episodes = app.items("Episode", ParentId=series)
        result = {(item["ParentIndexNumber"], item["IndexNumber"]): item["Id"] for item in episodes}
        assert len(result) == len(episodes)
        return result

    def settled():
        report = health()
        return (report["status"] == "Checked" and not report["running"] and not report["issues"]
                and not (native / "preview/plan.json").exists() and not list(native.glob("*pending*.json")))

    def verify(*added):
        expected = set(ids).union(added)
        try:
            wait_for(lambda: settled() and set(slots()) == expected and len(app.items("Episode")) == len(expected), 120)
        except AssertionError:
            print(health(), slots(), [(s["Name"], s["Id"]) for s in app.items("Series")])
            raise
        assert [s["Id"] for s in app.items("Series")] == [series]
        current = slots()
        assert ids.items() <= current.items()
        assert len(set(current.values())) == len(expected)
        for (item, user), data in saved.items():
            observed = progress(item, user)
            assert observed == data, (observed, data)
        ids.update(current)

    write_media(root, container, parts)
    source = media / story["alias"]
    original, = (source / "Season 01").glob("*.mp4")

    def add(number):
        video = original.with_name(original.name.replace("E01", f"E{number:02}"))
        os.link(original, video)
        return video

    def arm(target):
        for name in ("entered", "release", "finished"):
            (gate / name).unlink(missing_ok=True)
        (gate / "arm").write_text(target)

    def boot():
        docker("start", container)
        app.base = fixture_url(container)
        wait_for(lambda: app.call("/health", raw=True) == "Healthy", 120)

    def held(kind, review=False):
        wait_for(lambda: any(i["kind"] == kind and i["review"] == review for i in health()["issues"]))

    publish()
    config = f"/Plugins/{GUID}/Configuration"
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=False), 204)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    for task in ("RefreshLibrary", PREPARE, ACTIVATE):
        app.run_task(task)
    series, = [s["Id"] for s in app.items("Series")]
    ids = slots()
    assert ids.keys() == {(1, 1), (2, 1)}
    saved = {}

    def stamp(item, watched, resumed, seconds):
        app.call(f"/UserPlayedItems/{item}?userId={watched}", "POST")
        app.call(f"/UserItems/{item}/UserData?userId={resumed}", "POST",
                 {"PlaybackPositionTicks": seconds * 10_000_000, "IsFavorite": True})
        data = {user: progress(item, user) for user in (first, second)}
        assert data[watched]["Played"] and data[watched]["LastPlayedDate"] and data[watched]["PlayCount"]
        assert data[resumed]["PlaybackPositionTicks"] == seconds * 10_000_000 and data[resumed]["IsFavorite"]
        return data

    for item, watched, resumed, seconds in ((ids[1, 1], first, second, 37), (ids[2, 1], second, first, 68)):
        for user, data in stamp(item, watched, resumed, seconds).items():
            saved[item, user] = data
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=True), 204)
    app.run_task("RefreshLibrary")
    verify()
    print("Enrolled with watched and partial episodes for both viewers.")

    # A missing mount is not permission to remove any links. Jellyfin can
    # prune dangling links in the meantime, even if the guide never changed.
    before = registry.read_bytes()
    offline = root / "offline"
    source.rename(offline)
    app.run_task("RefreshLibrary")
    held("Storage")
    assert registry.read_bytes() == before
    pruned = (1, 1) not in slots()
    offline.rename(source)
    publish()
    verify()
    print("Source returned with the same IDs and viewer data. Pruned during outage:", pruned)

    time.sleep(7)  # Drain the last scan notification before the first import.
    # An additional episode does not change Ryokan's guide or trigger a full scan.
    two = add(2)
    for _ in range(3):
        notify(two)
    verify((1, 2))
    print("Repeated targeted events joined an unchanged guide exactly once.")

    # Jellyfin is already finishing its inventory when the new episode arrives.
    arm(json.loads(registry.read_text())["revision"])
    app.call("/Library/Refresh", "POST", expected=204)
    wait_for(lambda: (gate / "entered").exists())
    notify(add(3))
    (gate / "release").touch()
    verify((1, 3))
    print("An import during a scan joined automatically.")

    # Stop after Jellyfin has pruned the originals, before the worker can commit.
    # Another episode arrives while Jellyfin is down. Its notification is lost.
    arm(json.loads(registry.read_text())["revision"])
    add(4)
    publish()
    wait_for(lambda: (gate / "entered").exists())
    # First index of the incoming original. Its records must survive the
    # interrupted transfer as well as the existing grouped viewers' records.
    incoming, = [e["Id"] for e in app.items("Episode") if e["IndexNumber"] == 4]
    history = stamp(incoming, second, first, 55)
    (gate / "release").touch()
    wait_for(lambda: (gate / "finished").exists())
    arm("automatic-cutover")
    wait_for(lambda: (gate / "entered").exists())
    assert (native / "preview/rollback.json").exists()
    docker("kill", container)
    add(5)
    boot()
    verify((1, 4), (1, 5))
    for user, data in history.items():
        assert progress(ids[1, 4], user) == data
        saved[ids[1, 4], user] = data
    print("Interrupted activation and an offline import recovered on startup.")

    arm("automatic-cutover")
    add(6)
    publish()
    wait_for(lambda: (gate / "entered").exists())
    # Playback begins *after* planning. Cancellation must not withdraw
    # the episode from under the player, even while the viewer is paused.
    staged = slots()[1, 6]
    session = {"ItemId": staged, "PlaySessionId": uuid.uuid4().hex, "PositionTicks": 0}
    app.call("/Sessions/Playing", "POST", session, 204)

    def seek(offset):
        request = Request(f"{app.base}/Videos/{staged}/stream?static=true",
                          headers={"Authorization": f'MediaBrowser Token="{app.token}"',
                                   "Range": f"bytes={offset}-{offset + 4095}"})
        with urlopen(request, timeout=10) as stream:
            assert stream.status == 206 and stream.read() == original.read_bytes()[offset:offset + 4096]

    seek(0)
    app.call("/Sessions/Playing/Progress", "POST", dict(session, IsPaused=True, PositionTicks=510_000_000), 204)
    scan = next(t for t in app.call("/ScheduledTasks") if t["Key"] == "RefreshLibrary")
    app.call(f"/ScheduledTasks/Running/{scan['Id']}", "DELETE", expected=204)
    wait_for(lambda: (gate / "finished").read_text() == "cancelled")
    wait_for(lambda: health()["status"] == "WaitingForPlayback", 50)
    held("Playback")
    assert not any(i["review"] for i in health()["issues"])
    assert (native / "preview/rollback.json").exists() and slots()[1, 6] == staged
    seek(16384)
    app.call("/Sessions/Playing/Stopped", "POST", dict(session, PositionTicks=510_000_000), 204)
    wait_for(lambda: progress(staged, first)["PlaybackPositionTicks"] == 510_000_000)
    saved[staged, first] = progress(staged, first)
    verify((1, 6))
    assert ids[1, 6] == staged
    seek(32768)
    assert any(c["kind"] == "Added" and c["count"] == 1 for c in health()["recentChanges"])
    print("Cancelled scan kept the staged episode playable, then recovered its ID and fresh resume on stop.")

    before = registry.read_bytes()
    session = {"ItemId": ids[1, 2], "PlaySessionId": uuid.uuid4().hex, "PositionTicks": 0}
    app.call("/Sessions/Playing", "POST", session, 204)
    film = release(941003, "Harbor", "movie", "sequel", sequel["aniListId"])
    bonus = release(941004, "Postcard", "special", "side-story", sequel["aniListId"])
    parts.extend([film, bonus])
    write_media(root, container, [film, bonus])
    publish()
    held("Playback")
    assert slots() == ids and registry.read_bytes() == before
    app.call("/Sessions/Playing/Stopped", "POST", dict(session, PositionTicks=900_000_000), 204)
    # Jellyfin writes progress at stop. The deferred change must keep that fresh position.
    wait_for(lambda: progress(ids[1, 2], first)["PlaybackPositionTicks"] == 900_000_000)
    saved[ids[1, 2], first] = progress(ids[1, 2], first)
    verify((3, 1), (4, 1))
    print("Movie and special joined once after playback stopped.")

    before = registry.read_bytes()
    story["alias"] = "Unconfirmed"
    publish()
    held("Mapping", review=True)
    assert slots() == ids and registry.read_bytes() == before
    story["alias"] = source.name
    publish()
    verify()
    print("Conflicting identity stayed on hold until the guide agreed again.")

    # A same-path replacement while offline generates no new item or guide.
    def dimensions(season):
        item = app.call(f"/Items/{ids[season, 1]}?userId={first}")
        return item.get("RunTimeTicks"), item.get("Width")

    assert dimensions(1) == dimensions(2) == (6_000_000_000, 320)
    docker("exec", container, "/usr/lib/jellyfin-ffmpeg/ffmpeg", "-hide_banner", "-loglevel", "error",
           "-f", "lavfi", "-i", "color=c=olive:s=640x360:r=8:d=620",
           "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-y", "/media/new.mp4")
    docker("exec", container, "/usr/lib/jellyfin-ffmpeg/ffmpeg", "-hide_banner", "-loglevel", "error",
           "-f", "lavfi", "-i", "color=c=olive:s=480x270:r=8:d=420",
           "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-y", "/media/same-size.mp4")
    docker("stop", container)
    (media / "new.mp4").replace(original)
    # Pad the second new video to its original length. Only mtime changes.
    prior, = (media / sequel["alias"] / "Season 01").glob("*.mp4")
    with (media / "same-size.mp4").open("ab") as replacement:
        assert replacement.tell() < prior.stat().st_size
        replacement.truncate(prior.stat().st_size)
    (media / "same-size.mp4").replace(prior)
    boot()
    wait_for(lambda: dimensions(1) == (6_200_000_000, 640) and dimensions(2) == (4_200_000_000, 480), 120)
    verify()
    print("Jellyfin refreshed changed video data at the same path without a manual scan.")

    # A transcoder works behind an export alias. No catalog, library
    # notification, restart or user action accompanies the atomic rename.
    alias = media / sequel["alias"]
    physical = root / "cache" / "physical"
    alias.rename(physical)
    alias.symlink_to("../cache/physical", target_is_directory=True)
    time.sleep(8)  # Drain the previous targeted refresh during the title cooldown.
    verify()
    before = registry.read_bytes()
    (gate / "trace-enabled").touch()
    staged_video = physical / "Season 01" / ".publish.part"
    docker("exec", container, "/usr/lib/jellyfin-ffmpeg/ffmpeg", "-hide_banner", "-loglevel", "error",
           "-f", "lavfi", "-i", "color=c=teal:s=512x288:r=8:d=520",
           "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-f", "mp4",
           "/cache/physical/Season 01/.publish.part")

    def sample():
        request = Request(f"{app.base}/Videos/{ids[2, 1]}/stream?static=true",
                          headers={"Authorization": f'MediaBrowser Token="{app.token}"', "Range": "bytes=0-4095"})
        with urlopen(request, timeout=10) as stream:
            assert stream.status == 206
            return stream.read()

    old, new = prior.read_bytes()[:4096], staged_video.read_bytes()[:4096]
    assert old != new and sample() == old
    session = {"ItemId": ids[1, 3], "PlaySessionId": uuid.uuid4().hex, "PositionTicks": 0}
    app.call("/Sessions/Playing", "POST", session, 204)
    app.call("/Sessions/Playing/Progress", "POST", dict(session, IsPaused=True), 204)
    # Publish on the worker side of the mount. A host-side rename through
    # Docker Desktop file sharing can expose a transient negative lookup.
    assert sample() == old
    docker("exec", container, "mv", "-T", "/cache/physical/Season 01/.publish.part",
           "/cache/physical/Season 01/" + prior.name)
    assert sample() == new
    held("Playback")
    assert dimensions(2) == (4_200_000_000, 480) and sample() == new
    start = time.monotonic()
    app.call("/Sessions/Playing/Stopped", "POST", session, 204)
    while dimensions(2) != (5_200_000_000, 512):
        assert time.monotonic() - start < 100
        assert sample() == new
        time.sleep(1)
    assert sample() == new
    verify()
    assert registry.read_bytes() == before and not (gate / "trace").exists()
    (gate / "trace-enabled").unlink()
    print(f"Live replacement refreshed {time.monotonic() - start:.1f}s after playback stopped. Both profiles intact.")

    # Conflicting histories on the incoming original and the staged group
    # must not overwrite each other or cause an endless series of full scans.
    arm("automatic-staging")
    add(7)
    publish()
    wait_for(lambda: (gate / "entered").exists())
    staged = slots()[1, 7]
    incoming, = [e["Id"] for e in app.items("Episode") if e["IndexNumber"] == 7 and e["Id"] != staged]
    history = stamp(incoming, first, second, 47)
    other = stamp(staged, second, first, 76)
    (gate / "release").touch()
    held("History", review=True)
    assert slots() == ids
    assert all(progress(incoming, u) == data for u, data in history.items())
    assert all(progress(item, u) == data for (item, u), data in saved.items())
    (gate / "trace-enabled").touch()
    checked = health()["lastFullCheck"]
    publish()
    wait_for(lambda: health()["lastFullCheck"] != checked and not health()["running"])
    assert not (gate / "trace").exists()
    assert any(i["kind"] == "History" for i in health()["issues"])
    assert all(progress(incoming, u) == data for u, data in history.items())
    print("Conflicting progress stopped activation without triggering a scan loop.")
    # A fresh process must see the prior grouped record when the item returns.
    arm("automatic-staging")
    docker("stop", container)
    boot()
    wait_for(lambda: (gate / "entered").exists())
    assert slots()[1, 7] == staged
    assert all(progress(staged, u) == data for u, data in other.items())
    assert all(progress(incoming, u) == data for u, data in history.items())
    (gate / "release").touch()
    held("History", review=True)
    assert slots() == ids
    assert all(progress(item, u) == data for (item, u), data in saved.items())
    print("Both conflicting histories were intact across a restart.")


if __name__ == "__main__":
    main(run, install_current=True)
