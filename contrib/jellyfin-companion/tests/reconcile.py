"""Test MP4/MKV replacements and playback decisions in a disposable Jellyfin."""
import json
import os
import re
import uuid

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, Jellyfin, docker, fixture_url, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    first = app.setup("FixtureAdmin", uuid.uuid4().hex)
    secret = uuid.uuid4().hex
    second = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": secret})["Id"]
    viewer = Jellyfin(base, "ViewerFixture").call("/Users/AuthenticateByName", "POST",
                                                 {"Username": "Viewer", "Pw": secret})["AccessToken"]
    app.call("/Auth/Keys?app=RyokanFixture", "POST", expected=204)
    key, = [item["AccessToken"] for item in app.call("/Auth/Keys")["Items"] if item["AppName"] == "RyokanFixture"]
    endpoint = "/RyokanCompanion/Decisions"
    unauthorized = [("", 401), (viewer, 403), (app.token, 403)]
    for token, status in unauthorized:
        app.call(endpoint, token=token, expected=status)
    assert app.call(endpoint, token=key) == []

    story = release(930101, "River Crossing")
    sequel = release(930102, "Return Journey", "tv", "sequel", story["aniListId"])
    parts = [story, sequel]
    guide = group(story["aniListId"], "The Journey", [{"title": "Releases", "releases": parts}], parts)
    write_media(root, container, parts)
    media = root / "media"
    source = media / story["alias"]
    original, = (source / "Season 01").glob("*.mp4")
    native = root / "config/plugins" / ASSEMBLY / "native-franchise"
    cursors = native / "maintenance-cursors.json"
    catalog = media / ".ryokan-franchises.json"

    def publish(revision, *events):
        temp = catalog.with_suffix(".tmp")
        temp.write_text(json.dumps({"schemaVersion": 1, "franchises": [guide],
                                    "retirementRevision": revision, "retirements": events}))
        temp.replace(catalog)

    def automatic(enabled):
        url = f"/Plugins/{GUID}/Configuration"
        app.call(url, "POST", dict(app.call(url), EnableAutomaticUpdates=enabled), 204)

    def slots():
        episodes = app.items("Episode", ParentId=series)
        assert len(episodes) == 2
        return {e["ParentIndexNumber"]: e["Id"] for e in episodes}

    def progress(item):
        saved = {}
        for user in (first, second):
            data = app.call(f"/UserItems/{item}/UserData?userId={user}")
            saved[user] = {k: data.get(k) for k in ("Played", "PlaybackPositionTicks", "PlayCount", "LastPlayedDate", "IsFavorite")}
        return saved

    def advance(item, seconds):
        app.call(f"/UserItems/{item}/UserData?userId={second}", "POST",
                 {"PlaybackPositionTicks": seconds * 10_000_000, "IsFavorite": True})
        saved = progress(item)
        assert saved[first]["Played"] and saved[second]["IsFavorite"]
        assert saved[second]["PlaybackPositionTicks"] == seconds * 10_000_000
        return saved

    def replace(revision, old, target):
        docker("exec", container, "/usr/lib/jellyfin-ffmpeg/ffmpeg", "-hide_banner", "-loglevel", "error",
               "-i", "/" + old.relative_to(root).as_posix(), "-c", "copy", "/" + target.relative_to(root).as_posix())
        old.unlink()
        publish(revision, dict(id=revision, alias=story["alias"], sourceProviderId=story["sourceProviderId"],
                               paths=[old.relative_to(source).as_posix()], replacement=target.relative_to(source).as_posix(),
                               replacementBytes=target.stat().st_size))
        # The first receipt can land between the initial cursor write and
        # watcher attachment. No scan or playback event should be needed to
        # wake Companion. It must arrange indexing and retain both histories.
        if revision != 1:
            app.run_task("RefreshLibrary")

    def finished(revision):
        cursor, = json.loads(cursors.read_text()).values()
        return (cursor["revision"] == revision and not (native / "maintenance-pending.json").exists()
                and app.call(endpoint, token=key) == [])

    def verify(revision, target, saved):
        try:
            wait_for(lambda: finished(revision), 120)
        except AssertionError as error:
            cursor, = json.loads(cursors.read_text()).values()
            health = app.call("/RyokanCompanion/Health")
            raise AssertionError((revision, cursor["revision"], health["status"], health["issues"])) from error
        item = slots()[1]
        assert slots()[2] == unchanged and len(app.items("Episode")) == 2
        assert [s["Id"] for s in app.items("Series")] == [series]
        assert progress(item) == saved
        link = generated.with_suffix(target.suffix)
        assert os.readlink(link) == "/" + target.relative_to(root).as_posix()
        assert os.readlink(link.with_suffix(".en.srt")) == "/" + target.with_suffix(".en.srt").relative_to(root).as_posix()
        return item

    publish(0)
    automatic(False)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    for task in ("RefreshLibrary", PREPARE, ACTIVATE):
        app.run_task(task)
    series, = [s["Id"] for s in app.items("Series")]
    start, unchanged = slots()[1], slots()[2]
    layout = json.loads((native / "library-groups.json").read_text())["groups"][0]["layout"]
    generated = root / layout["seriesPath"].lstrip("/") / "Season 01/S01E01.mp4"
    app.call(f"/UserPlayedItems/{start}?userId={first}", "POST")
    initial = advance(start, 37)
    automatic(True)
    app.run_task("RefreshLibrary")
    wait_for(lambda: finished(0))

    mkv = original.with_suffix(".mkv")
    replace(1, original, mkv)
    alternate = verify(1, mkv, initial)
    assert alternate != start
    returning = advance(alternate, 63)
    replace(2, mkv, original)
    assert verify(2, original, returning) == start
    print("Both format changes kept watched state and the latest resume position automatically.", flush=True)

    for revision, choice, old, target, current_id, returning_id in (
        (3, "current", original, mkv, start, alternate),
        (4, "returning", mkv, original, alternate, start),
    ):
        if revision == 3:
            # A different favourite flag alone must not create another question.
            app.call(f"/UserItems/{current_id}/UserData?userId={first}", "POST",
                     {**progress(current_id)[first], "IsFavorite": True})
        current = advance(current_id, 30 * revision)
        # Simulate a legacy cursor with no proof the returning history is unchanged.
        entries = json.loads(cursors.read_text())
        for entry in entries.values():
            assert entry["departed"]
            del entry["departed"]
        cursors.write_text(json.dumps(entries))
        replace(revision, old, target)
        case, = wait_for(lambda: app.call(endpoint, token=key), 120)
        assert set(case) == {"id", "sourceProviderId", "title", "episode", "end", "currentFormat", "replacementFormat", "conflicts"}
        assert re.fullmatch("[0-9a-fA-F]{64}", case["id"])
        assert case["title"] == story["title"] and case["sourceProviderId"] == story["sourceProviderId"]
        assert case["episode"] == 1 and case["end"] == 1 and case["conflicts"] == 1
        assert case["currentFormat"] == old.suffix[1:] and case["replacementFormat"] == target.suffix[1:]
        url = f"{endpoint}/{case['id']}/{choice}"
        for token, status in unauthorized:
            app.call(url, "POST", token=token, expected=status)
        assert app.call(endpoint, token=key) == [case]
        assert generated.with_suffix(old.suffix).is_symlink() and not os.path.lexists(generated.with_suffix(target.suffix))
        if revision == 3:
            session = {"ItemId": unchanged, "PlaySessionId": uuid.uuid4().hex, "PositionTicks": 0}
            app.call("/Sessions/Playing", "POST", session, 204)
        app.call(url, "POST", token=key, expected=204)
        app.call(url, "POST", token=key, expected=409)
        if revision == 3:
            wait_for(lambda: any(i["kind"] == "Playback" for i in app.call("/RyokanCompanion/Health")["issues"]))
            assert app.call(endpoint, token=key) == []
            assert os.readlink(generated) == "/" + old.relative_to(root).as_posix()
            app.call("/Sessions/Playing/Stopped", "POST", session, 204)
        # No manual scan after choosing. The worker must retry the exact episode.
        expected = current if choice == "current" else {first: current[first], second: returning[second]}
        assert verify(revision, target, expected) == returning_id
        assert progress(returning_id)[first]["IsFavorite"]
        app.call(url, "POST", token=key, expected=409)
        returning = current
    print("Both playback choices worked via API key and a stale choice could not be applied twice.", flush=True)
    docker("restart", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    app.run_task("RefreshLibrary")
    assert verify(4, original, expected) == start
    print("Selected progress survived a server restart and rescan.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
