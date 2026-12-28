"""Move an active five-release storyline between native series using generated media."""
import json
import os
import uuid
from urllib.request import Request, urlopen

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, Jellyfin, docker, fixture_url, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    first = app.setup("FixtureAdmin", uuid.uuid4().hex)
    second = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": uuid.uuid4().hex})["Id"]
    main_title = release(19603, "Main Fate story")
    bonus = release(21318, "Alternate ending", "special", "alternate", 19603)
    branch = [release(i, title, fmt) for i, title, fmt in [
        (97815, "First Order", "special"), (103276, "Camelot I", "movie"), (103277, "Camelot II", "movie"),
        (103275, "Babylonia", "tv"), (116756, "Solomon", "movie")]]
    parts = [main_title, bonus, *branch]
    write_media(root, container, parts)
    episodes = root / "media/Babylonia/Season 01"
    initial, = episodes.glob("*.mp4")
    for number in range(2, 22):
        os.link(initial, episodes / f"Babylonia S01E{number:02}.mp4")
    native = root / "config/plugins" / ASSEMBLY / "native-franchise"
    guide = group(19603, "Fate", [{"title": "Releases", "releases": parts}], [main_title])
    def publish():
        target = root / "media/.ryokan-franchises.json"
        tmp = target.with_suffix(".tmp")
        tmp.write_text(json.dumps({"schemaVersion": 1, "franchises": [guide]}))
        tmp.replace(target)
    def configure(**updates):
        url = f"/Plugins/{GUID}/Configuration"
        app.call(url, "POST", dict(app.call(url), **updates), 204)
    def shows():
        return {s["Name"]: s["Id"] for s in app.items("Series")}
    def slots(series):
        return {(e["ParentIndexNumber"], e["IndexNumber"]): e["Id"] for e in app.items("Episode", ParentId=series)}
    def progress(uid, item, value=None):
        url = f"/UserItems/{item}/UserData?userId={uid}"
        if value is not None:
            app.call(url, "POST", value)
        full = app.call(url)
        return {k: full.get(k) for k in ("Played", "PlaybackPositionTicks", "PlayCount", "LastPlayedDate", "IsFavorite")}
    publish()
    configure(EnableAutomaticUpdates=False)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []} for k in ("Series", "Season", "Episode")]}}, 204)
    app.run_task("RefreshLibrary")
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    assert set(shows()) == {"Fate"}
    parent = shows()["Fate"]
    old = slots(parent)
    assert len(old) == 27
    app.call(f"/UserPlayedItems/{old[6, 18]}?userId={first}", "POST")
    watched = progress(first, old[6, 18])
    resumed = progress(second, old[6, 18], {"PlaybackPositionTicks": 370000000, "IsFavorite": True})
    assert watched["Played"] and resumed["PlaybackPositionTicks"] == 370000000
    ids = [r["aniListId"] for r in branch]
    guide["playbackStorylines"] = [{"anchorId": ids[0], "title": "Fate/Grand Order", "releaseIds": ids, "routeIds": list(ids)}]
    # A file arriving in an already registered season must finish its ordinary
    # update before ownership changes. The existing episodes retain their IDs.
    main_folder = root / "media/Main Fate story/Season 01"
    first_main, = main_folder.glob("*.mp4")
    os.link(first_main, main_folder / "Main Fate story S01E02.mp4")
    publish()
    configure(EnableAutomaticUpdates=True, AutomaticFranchiseIds=[guide["franchiseId"]])
    app.run_task("RefreshLibrary")
    def settled():
        registry = json.loads((native / "library-groups.json").read_text())
        return len(registry["groups"]) == 2 and not (native / "storyline-pending.json").exists()
    wait_for(settled, 125)
    def verify(count, parent_count=2):
        current = shows()
        assert current.keys() == {"Fate", "Fate/Grand Order"} and current["Fate"] == parent, current
        child = current["Fate/Grand Order"]
        main_slots = slots(parent)
        assert main_slots.keys() == {(1, i) for i in range(1, parent_count + 1)} | {(2, 1)}
        assert all(main_slots[k] == item for k, item in old.items() if k[0] < 3)
        new = slots(child)
        assert len(new) == count and len(app.items("Episode")) == count + parent_count + 1
        seasons = app.items("Season", ParentId=child, Fields="ProviderIds")
        assert len(seasons) == len(guide["playbackStorylines"][0]["releaseIds"])
        assert [int(s["ProviderIds"]["AniList"]) for s in sorted(seasons, key=lambda s: s["IndexNumber"])] == ids
        assert progress(first, new[4, 18]) == watched and progress(second, new[4, 18]) == resumed
        assert not app.items("BoxSet")
        return child, new
    child, existing = verify(25)

    # Replay the exact durable state of an interruption after the cutover scan,
    # before its commit marker was retired. Recovery runs even with updates off.
    configure(EnableAutomaticUpdates=False)
    committed, = (native / "storyline-history").glob("*/completed.json")
    (native / "storyline-pending.json").write_bytes(committed.read_bytes())
    docker("restart", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    wait_for(lambda: not (native / "storyline-pending.json").exists(), 120)
    assert shows() == {"Fate": parent} and slots(parent)[6, 18] == old[6, 18]
    assert progress(first, old[6, 18]) == watched and progress(second, old[6, 18]) == resumed
    configure(EnableAutomaticUpdates=True, AutomaticFranchiseIds=[guide["franchiseId"]])
    app.run_task("RefreshLibrary")
    wait_for(settled, 125)
    child, existing = verify(25)
    request = Request(f"{app.base}/Videos/{existing[4,18]}/stream?static=true",
                      headers={"Authorization": f'MediaBrowser Token="{app.token}"', "Range": "bytes=0-31"})
    with urlopen(request) as stream:
        assert stream.status == 206 and b"ftyp" in stream.read(32)
    extra = release(9900001, "An independently titled continuation", "tv", "sequel", ids[-1])
    parts.append(extra)
    guide["releaseOrder"].append(extra["aniListId"])
    ids.append(extra["aniListId"])
    guide["playbackStorylines"][0]["routeIds"].append(extra["aniListId"])
    # The scoped parent is ready. Building its plan must not re-enroll
    # the child that the automatic check deferred for playback.
    session = {"ItemId": existing[4, 17], "PlaySessionId": uuid.uuid4().hex, "PositionTicks": 0}
    app.call("/Sessions/Playing", "POST", session, 204)
    os.link(first_main, main_folder / "Main Fate story S01E03.mp4")
    publish()
    write_media(root, container, [extra])
    app.run_task("RefreshLibrary")
    wait_for(lambda: (1, 3) in slots(parent) and not (native / "preview/plan.json").exists()
             and any(i["kind"] == "Playback" and not i["review"] for i in app.call("/RyokanCompanion/Health")["issues"]), 125)
    assert slots(child) == existing
    app.call("/Sessions/Playing/Stopped", "POST", dict(session, PositionTicks=550_000_000), 204)
    # Jellyfin can show the new season during the cutover scan, while the
    # rollback journal is still active. Restart only after Companion commits
    # the addition and verifies playback records. Recovery is tested above.
    wait_for(lambda: len(slots(child)) == 26 and len(shows()) == 2
             and not (native / "preview/plan.json").exists(), 125)
    assert verify(26, 3)[1].items() >= existing.items()
    assert progress(first, existing[4, 17])["PlaybackPositionTicks"] == 550_000_000
    docker("restart", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    app.run_task("RefreshLibrary")
    assert verify(26, 3)[1].items() >= existing.items()
    print("Verified five releases, 25 distinct playable items, two viewers, a later import and restart.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
