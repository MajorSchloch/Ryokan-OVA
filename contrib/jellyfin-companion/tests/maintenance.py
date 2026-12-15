"""Verify receipt-backed native updates against an isolated Jellyfin with generated media."""
import json
import os
import uuid
from urllib.request import Request, urlopen

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, Jellyfin, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    first = app.setup("FixtureAdmin", uuid.uuid4().hex)
    second = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": uuid.uuid4().hex})["Id"]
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

    def publish(revision, *events):
        guide = group(story["aniListId"], "The Journey", [{"title": "Releases", "releases": parts}],
                      [item for item in (story, sequel) if item in parts])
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
    app.call(f"/UserPlayedItems/{resumed}?userId={first}", "POST")
    app.call(f"/UserItems/{resumed}/UserData?userId={second}", "POST",
             {"PlaybackPositionTicks": 370000000, "IsFavorite": True})
    saved = [progress(user, resumed) for user in (first, second)]
    assert saved[0]["Played"] and saved[1]["PlaybackPositionTicks"] == 370000000 and saved[1]["IsFavorite"]
    automatic(True)
    scan(lambda: (native / "maintenance-cursors.json").exists() and settled())
    baseline = registry.read_bytes()
    layout = json.loads(baseline)["groups"][0]["layout"]
    generated = root / layout["seriesPath"].lstrip("/")
    one = generated / "Season 01/S01E01.mp4"
    two = generated / "Season 01/S01E02.mp4"

    def verified(expected):
        return (settled() and slots() == expected and [s["Id"] for s in app.items("Series")] == [series]
                and len(app.items("Episode")) == len(expected)
                and [progress(user, resumed) for user in (first, second)] == saved)

    # A missing mount cannot retire a release, even if its entire folder is gone.
    offline = root / "offline"
    source.rename(offline)
    scan(lambda: json.loads(review.read_text()))
    assert registry.read_bytes() == baseline and one.is_symlink() and two.is_symlink()
    offline.rename(source)
    scan(lambda: verified(ids))
    print("A temporary source outage preserved both links, episode IDs and viewer data.", flush=True)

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
    publish(2, upgrade)
    scan(lambda: (1, 3) in slots() and verified({**ids, (1, 3): slots()[1, 3]})
         and os.readlink(two) == "/media/" + new.relative_to(media).as_posix())
    ids[1, 3] = slots()[1, 3]
    playback = [json.loads(path.read_text()) for path in (native / "playback").glob("*.json")]
    assert any(record["NativeId"].replace("-", "") == resumed and record["Data"]["PlaybackPositionTicks"] == 370000000
               for batch in playback for record in batch)
    assert os.readlink(two.with_suffix(".en.srt")) == "/media/" + new.with_suffix(".en.srt").relative_to(media).as_posix()
    request = Request(f"{app.base}/Videos/{resumed}/stream?static=true",
                      headers={"Authorization": f'MediaBrowser Token="{app.token}"', "Range": "bytes=0-31"})
    with urlopen(request) as stream:
        assert stream.status == 206 and b"ftyp" in stream.read(32)
    print("Verified a renamed replacement, subtitle link, playback and two viewers' progress.", flush=True)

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
    print("Verified selective retirement, re-addition and rejection of the stale receipt.", flush=True)

    # The release is no longer in the guide, but its final receipt still identifies it.
    folder = media / bonus["alias"]
    movie, = (folder / "Season 01").glob("*.mp4")
    app.call(f"/UserPlayedItems/{ids[3, 1]}?userId={first}", "POST")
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
    assert slots()[4, 1] not in ids.values() and not progress(first, slots()[4, 1])["Played"]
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
    scan(lambda: generated.exists() and verified({**retained, (4, 1): slots().get((4, 1))}))
    print("Verified a missing catalog entry, complete retirement and automatic re-enrollment.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
