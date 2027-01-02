"""Verify receipt-backed native updates against an isolated Jellyfin with generated media."""
import json
import os
import subprocess
import uuid
from urllib.request import Request, urlopen

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, ROOT, Jellyfin, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    password, secret = uuid.uuid4().hex, uuid.uuid4().hex
    first = app.setup("FixtureAdmin", password)
    second = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": secret})["Id"]
    endpoint = "/RyokanCompanion/Health"
    app.call(endpoint, token="", expected=401)
    other = Jellyfin(base, "ViewerFixture", device="viewer-player")
    other.token = other.call("/Users/AuthenticateByName", "POST", {"Username": "Viewer", "Pw": secret})["AccessToken"]
    app.call(endpoint, token=other.token, expected=403)
    pages = app.call("/web/ConfigurationPages")
    assert any(page["Name"] == "RyokanCompanion" and uuid.UUID(page["PluginId"]) == uuid.UUID(GUID) for page in pages)

    def health():
        report = app.call(endpoint)
        assert all(text not in json.dumps(report) for text in ("/media/", "/config/", first, second, "PlaybackPositionTicks"))
        return report

    def complete():
        report = health()
        return (report["status"] == "Checked" and not report["running"] and report["lastFullCheck"]
                and not report["issues"] and report)

    def check_browser(review, automatic=False):
        if args.playwright:
            subprocess.run(["node", str(ROOT / "tests/health_browser.cjs")], check=True, text=True, input=json.dumps({
                "base": base, "username": "FixtureAdmin", "password": password, "review": review, "automatic": automatic,
                "playwright": str(args.playwright.resolve()), "output": str(args.output.resolve()) if args.output else None,
            }))

    story = release(930001, "River Crossing")
    sequel = release(930002, "Return Journey", "tv", "sequel", story["aniListId"])
    bonus = release(930003, "Bridge Crossing", "ova", "side-story", story["aniListId"])
    parts = [story, sequel, bonus]
    write_media(root, container, parts)
    media = root / "media"
    source = media / story["alias"]
    episode, = (source / "Season 01").glob("*.mp4")
    original = episode.with_name(episode.name.replace("E01", "E02"))
    os.link(episode, original)
    original.with_suffix(".en.srt").write_bytes(episode.with_suffix(".en.srt").read_bytes())
    native = root / "config/plugins" / ASSEMBLY / "native-franchise"
    registry = native / "library-groups.json"
    review = native / "automatic-review.json"
    catalog = media / ".ryokan-franchises.json"

    old_title = "The Journey (Movie)"
    title = old_title

    def publish(revision, *events):
        guide = group(story["aniListId"], title, [{"title": "Releases", "releases": parts}],
                      [item for item in (story, sequel) if item in parts])
        guide["franchiseId"] = "ryokan:" + "a" * 32
        if title != old_title:
            guide["replacesMovieTitle"] = old_title
        temp = catalog.with_suffix(".tmp")
        temp.write_text(json.dumps({"schemaVersion": 1, "franchises": [guide] if len(parts) > 1 else [],
                                    "registeredOnly": [guide] if len(parts) == 1 else [],
                                    "retirementRevision": revision, "retirements": list(events)}))
        temp.replace(catalog)

    def automatic(value):
        url = f"/Plugins/{GUID}/Configuration"
        app.call(url, "POST", dict(app.call(url), EnableAutomaticUpdates=value), 204)

    def progress(viewer, item):
        data = app.call(f"/UserItems/{item}/UserData?userId={viewer}")
        return {k: data.get(k) for k in ("Played", "PlaybackPositionTicks", "PlayCount", "LastPlayedDate", "IsFavorite")}

    def save_progress(item, watched_by, resumed_by, seconds):
        ticks = seconds * 10_000_000
        app.call(f"/UserPlayedItems/{item}?userId={watched_by}", "POST")
        app.call(f"/UserItems/{item}/UserData?userId={resumed_by}", "POST",
                 {"PlaybackPositionTicks": ticks, "IsFavorite": True})
        saved = {user: progress(user, item) for user in (first, second)}
        assert saved[watched_by]["Played"] and not saved[resumed_by]["Played"]
        assert saved[resumed_by]["PlaybackPositionTicks"] == ticks and saved[resumed_by]["IsFavorite"]
        return saved

    def slots():
        episodes = app.items("Episode", ParentId=series)
        result = {(item["ParentIndexNumber"], item["IndexNumber"]): item["Id"] for item in episodes}
        assert len(result) == len(episodes)
        return result

    def settled():
        return (not list(native.glob("*pending*.json")) and not (native / "preview/plan.json").exists()
                and json.loads(review.read_text()) == [])

    def scan(condition):
        app.run_task("RefreshLibrary")
        wait_for(condition, 120)

    publish(0)
    automatic(False)
    assert health()["status"] == "Disabled"
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    app.run_task("RefreshLibrary")
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    show, = app.items("Series")
    series = show["Id"]
    ids = slots()
    assert ids.keys() == {(1, 1), (1, 2), (2, 1), (3, 1)}
    resumed = ids[1, 2]
    saved = {resumed: save_progress(resumed, first, second, 37)}
    automatic(True)
    scan(lambda: (native / "maintenance-cursors.json").exists() and settled())
    assert wait_for(complete)["registered"] == 1
    baseline = registry.read_bytes()
    layout = json.loads(baseline)["groups"][0]["layout"]
    generated = root / layout["seriesPath"].lstrip("/")
    one = generated / "Season 01/S01E01.mp4"
    two = generated / "Season 01/S01E02.mp4"

    def verified(expected):
        return (settled() and slots() == expected and [s["Id"] for s in app.items("Series")] == [series]
                and len(app.items("Episode")) == len(expected)
                and all(progress(user, item) == snapshot for item in expected.values() if item in saved
                        for user, snapshot in saved[item].items()))

    # A timestamp-only hint must check the folder without claiming
    # another full audit. No scan or catalog event accompanies this edit.
    def local_check():
        report = complete()
        return report and report["lastAttempt"] != report["lastFullCheck"] and report

    (episode.parent / "notes.txt").write_text("sidecar")
    checked = wait_for(local_check, 60)
    assert checked["playbackOrder"]["verified"] == 1
    assert verified(ids) and registry.read_bytes() == baseline
    print("Verified a local source check with the previous full audit and viewer progress intact.", flush=True)

    # A catalog-only correction must also reach native clients and survive
    # every replacement and retirement below without changing the inventory.
    cursor = native / "maintenance-cursors.json"
    original_cursor = cursor.read_bytes()
    nfo = generated / "tvshow.nfo"
    original_nfo = nfo.read_bytes()
    assert show["Name"] == old_title and old_title.encode() in original_nfo
    url = f"/Items/{series}"
    item = app.call(f"{url}?userId={first}")
    app.call(url, "POST", dict(item, LockData=True), 204)
    # Saving a lock can rewrite the NFO in Jellyfin's own dialect.
    locked_nfo = nfo.read_bytes()
    title = "The Journey"
    publish(0)
    scan(lambda: json.loads(registry.read_bytes())["groups"][0]["guide"]["title"] == title and complete())
    assert app.call(f"{url}?userId={first}")["Name"] == old_title and nfo.read_bytes() == locked_nfo
    latest = f"/Items/Latest?userId={first}&groupItems=true"
    assert app.call(latest)[0]["Name"] == old_title
    item = app.call(f"{url}?userId={first}")
    app.call(url, "POST", dict(item, LockData=False), 204)

    # Restore the original generated sidecar after testing the lock.
    nfo.write_bytes(original_nfo)
    # Jellyfin also propagates its own lock changes to every child.
    children = {f: f.read_bytes() for f in generated.glob("Season */*.nfo")}
    assert children

    def corrected():
        return (complete() and app.call(f"{url}?userId={first}")["Name"] == title
                and all(i["SeriesName"] == title for i in app.items("Season,Episode")) and verified(ids))

    scan(corrected)
    assert app.call(latest)[0]["Name"] == title
    assert all(f.read_bytes() == data for f, data in children.items())
    assert nfo.read_bytes() == original_nfo.replace(old_title.encode(), title.encode())
    baseline = registry.read_bytes()
    assert json.loads(baseline)["groups"][0]["layout"] == layout and cursor.read_bytes() == original_cursor
    stamp = nfo.stat().st_mtime_ns
    scan(corrected)
    assert nfo.stat().st_mtime_ns == stamp and registry.read_bytes() == baseline
    print("Verified a locked name, in-place TV title correction, native children and both viewers.", flush=True)

    # A missing mount cannot retire a release, even if its entire folder is gone.
    offline = root / "offline"
    source.rename(offline)
    scan(lambda: json.loads(review.read_text()))
    assert registry.read_bytes() == baseline and one.is_symlink() and two.is_symlink()
    wait_for(lambda: any(i["title"] == "The Journey" and i["kind"] == "Storage" and not i["review"]
                         for i in health()["issues"]))
    check_browser(review=False)
    offline.rename(source)
    scan(lambda: verified(ids))
    wait_for(complete)
    print("A temporary source outage preserved both links, episode IDs and viewer data.", flush=True)

    story["alias"] = "Changed folder"
    publish(0)
    scan(lambda: any(i["kind"] == "Mapping" and i["review"] for i in health()["issues"]))
    assert registry.read_bytes() == baseline
    check_browser(review=True)
    story["alias"] = source.name
    publish(0)
    scan(lambda: verified(ids) and complete())
    # Bad catalog data must not replace the previous successful check with a clean result.
    before_error = complete()["lastFullCheck"]
    catalog.write_text("{")
    scan(lambda: health()["status"] == "Failed")
    assert health()["lastFullCheck"] == before_error and registry.read_bytes() == baseline
    publish(0)
    scan(lambda: verified(ids) and complete())
    print("Verified administrator access, automatic waits, identity conflicts and recovery.", flush=True)

    # A plausible filename alone and evidence for another provider are insufficient.
    new = original.with_name("River Crossing Restored S01E02.mp4")
    original.rename(new)
    original.with_suffix(".en.srt").rename(new.with_suffix(".en.srt"))
    upgrade = dict(id=2, alias=story["alias"], sourceProviderId=story["sourceProviderId"],
                   paths=[original.relative_to(source).as_posix()], replacementBytes=new.stat().st_size,
                   replacement=new.relative_to(source).as_posix())
    publish(1, dict(upgrade, id=1, sourceProviderId=sequel["sourceProviderId"]))
    scan(lambda: json.loads(review.read_text()))
    assert registry.read_bytes() == baseline
    assert os.readlink(two) == "/media/" + original.relative_to(media).as_posix()
    # A distinct new episode should still join through the ordinary append pass.
    third = episode.with_name(episode.name.replace("E01", "E03"))
    os.link(episode, third)
    session = {"ItemId": ids[2, 1], "PlaySessionId": uuid.uuid4().hex, "PositionTicks": 0}
    app.call("/Sessions/Playing", "POST", session, 204)
    paused = {"ItemId": ids[1, 1], "PlaySessionId": uuid.uuid4().hex, "PositionTicks": 450_000_000}
    other.call("/Sessions/Playing", "POST", paused, 204)
    other.call("/Sessions/Playing/Progress", "POST", dict(paused, IsPaused=True), 204)
    publish(2, upgrade)
    scan(lambda: [(i["kind"], i["review"]) for i in health()["issues"]] == [("Playback", False)])
    assert health()["issues"][0]["work"] == "Source file changes"
    assert registry.read_bytes() == baseline and json.loads(review.read_text()) == []
    # Jellyfin may already have pruned the deliberately broken E02 link
    # during the wrong-provider scan. Both playing slots must stay intact.
    held_slots = slots()
    assert held_slots[1, 1] == paused["ItemId"] and held_slots[2, 1] == session["ItemId"]
    checked = health()["lastFullCheck"]
    app.call("/Sessions/Playing/Stopped", "POST", session, 204)
    wait_for(lambda: health()["lastFullCheck"] != checked)
    assert [(i["kind"], i["review"]) for i in health()["issues"]] == [("Playback", False)]
    assert registry.read_bytes() == baseline and slots() == held_slots
    request = Request(f"{base}/Videos/{paused['ItemId']}/stream?static=true",
                      headers={"Authorization": f'MediaBrowser Token="{other.token}"', "Range": "bytes=4096-8191"})
    with urlopen(request, timeout=10) as stream:
        assert stream.status == 206 and stream.read() == episode.read_bytes()[4096:8192]
    print("Source change deferred until both the playing and paused viewer stopped, without a review case.", flush=True)
    other.call("/Sessions/Playing/Stopped", "POST", paused, 204)
    wait_for(lambda: (1, 3) in slots() and verified({**ids, (1, 3): slots()[1, 3]})
             and os.readlink(two) == "/media/" + new.relative_to(media).as_posix(), 120)
    ids[1, 3] = slots()[1, 3]
    assert progress(second, ids[1, 1])["PlaybackPositionTicks"] == paused["PositionTicks"]
    changed = wait_for(complete)["lastChange"]
    assert changed["title"] == title and changed["replaced"] == 1 and changed["removed"] == 0
    actions = health()["recentChanges"]
    assert any(c["kind"] == "Replaced" and c["count"] == 1 for c in actions), actions
    assert any(c["kind"] == "Added" and c["count"] == 1 for c in actions), actions
    assert all(set(c) == {"title", "kind", "at", "count"} for c in actions)
    check_browser(review=False, automatic=True)
    playback = [json.loads(path.read_text()) for path in (native / "playback").glob("*.json")]
    assert any(record["NativeId"].replace("-", "") == resumed and record["Data"]["PlaybackPositionTicks"] == 370000000
               for batch in playback for record in batch)
    assert os.readlink(two.with_suffix(".en.srt")) == "/media/" + new.with_suffix(".en.srt").relative_to(media).as_posix()
    request = Request(f"{app.base}/Videos/{resumed}/stream?static=true",
                      headers={"Authorization": f'MediaBrowser Token="{app.token}"', "Range": "bytes=0-31"})
    with urlopen(request) as stream:
        assert stream.status == 206 and b"ftyp" in stream.read(32)
    print("Verified a renamed replacement, subtitle link, playback and two viewers' progress.", flush=True)

    # Reverse the viewers for E01 so swapping the two episodes' history also fails.
    saved[ids[1, 1]] = save_progress(ids[1, 1], second, first, 63)
    retired = dict(id=3, sourceProviderId=story["sourceProviderId"], alias=story["alias"],
                   paths=[episode.relative_to(source).as_posix()])
    removed = root / episode.name
    episode.rename(removed)
    episode.with_suffix(".en.srt").rename(removed.with_suffix(".en.srt"))
    publish(3, retired)
    scan(lambda: not os.path.lexists(one)
         and verified({key: value for key, value in ids.items() if key != (1, 1)}))
    assert not os.path.lexists(one) and not os.path.lexists(one.with_suffix(".en.srt"))
    assert not one.with_suffix(".nfo").exists() and two.is_symlink()
    changed = wait_for(complete)["lastChange"]
    assert changed["removed"] == 1 and changed["replaced"] == 0

    # An obsolete receipt must never remove a restored episode on a later outage.
    removed.rename(episode)
    removed.with_suffix(".en.srt").rename(episode.with_suffix(".en.srt"))
    publish(3)
    scan(lambda: verified(ids) and one.is_symlink())
    episode.rename(removed)
    publish(3, retired)
    scan(lambda: json.loads(review.read_text()))
    assert one.is_symlink()
    removed.rename(episode)
    publish(3)
    scan(lambda: verified(ids))
    print("Verified selective retirement, both viewers' progress after re-addition and stale receipt rejection.", flush=True)

    # The release is no longer in the guide, but its final receipt still identifies it.
    folder = media / bonus["alias"]
    movie, = (folder / "Season 01").glob("*.mp4")
    save_progress(ids[3, 1], first, second, 51)
    parts.remove(bonus)
    folder.rename(offline)
    publish(4, dict(id=4, sourceProviderId=bonus["sourceProviderId"], alias=bonus["alias"],
                    paths=[movie.relative_to(folder).as_posix()], wholeRelease=True))
    scan(lambda: not (generated / "Season 03").exists()
         and verified({key: value for key, value in ids.items() if key[0] != 3}))
    assert not (generated / "Season 03").exists() and (offline / movie.relative_to(folder)).is_file()
    assert new.is_file() and episode.is_file()
    print("Verified whole-release retirement with a smaller guide and stable remaining episodes.", flush=True)

    # The remaining base becomes a registered-only guide. It still receives imports.
    folder = media / sequel["alias"]
    video, = (folder / "Season 01").glob("*.mp4")
    parts.remove(sequel)
    folder.rename(root / "retained")
    publish(5, dict(id=5, sourceProviderId=sequel["sourceProviderId"], alias=sequel["alias"],
                    paths=[video.relative_to(folder).as_posix()], wholeRelease=True))
    retained = {k: v for k, v in ids.items() if k[0] == 1}
    scan(lambda: not (generated / "Season 02").exists() and verified(retained))
    fourth = episode.with_name(episode.name.replace("E01", "E04"))
    os.link(episode, fourth)
    scan(lambda: (1, 4) in slots() and verified({**retained, (1, 4): slots()[1, 4]}))
    retained[1, 4] = slots()[1, 4]

    # Reusing a path for a different title can leak the previous viewer's history.
    movie = release(930004, "Another Journey", "movie", "side-story", story["aniListId"])
    parts.append(movie)
    write_media(root, container, [movie])
    publish(5)
    scan(lambda: (4, 1) in slots() and verified({**retained, (4, 1): slots()[4, 1]}))
    movie_id = slots()[4, 1]
    assert movie_id not in ids.values()
    for user in (first, second):
        data = progress(user, movie_id)
        assert not data["Played"] and not data["IsFavorite"] and data["PlaybackPositionTicks"] == 0
    saved[movie_id] = save_progress(movie_id, first, second, 91)
    print("Verified singleton imports and reserved slots for retired releases.", flush=True)

    # Losing the entire catalog alone must not tear down the registration.
    parts.clear()
    directory = media / movie["alias"]
    events = [dict(id=number, sourceProviderId=part["sourceProviderId"], alias=part["alias"], wholeRelease=True,
                   paths=sorted(video.relative_to(base).as_posix() for video in base.rglob("*.mp4")))
              for number, part, base in ((6, story, source), (7, movie, directory))]
    unchanged = registry.read_bytes()
    source.rename(root / "retained-series")
    directory.rename(root / "retained-movie")
    publish(5)
    scan(lambda: json.loads(review.read_text()))
    assert unchanged == registry.read_bytes() and two.is_symlink()
    publish(7, *events)
    scan(lambda: settled() and not generated.exists() and not json.loads(registry.read_text())["groups"]
         and not app.items("Series"))

    # Emptying the library doesn't opt out of automatic grouping.
    (root / "retained-series").rename(source)
    (root / "retained-movie").rename(directory)
    parts.extend([story, movie])
    publish(7)
    scan(lambda: generated.exists() and verified({**retained, (4, 1): movie_id}))
    print("Verified complete retirement and automatic re-enrollment with the same IDs and viewer data.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
