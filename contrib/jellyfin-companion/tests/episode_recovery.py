"""Fill two gaps in a series whose physical season slots differ from the watch guide."""
from concurrent.futures import ThreadPoolExecutor
import json
import os
import time
from urllib.request import Request, urlopen
import uuid

from gap_recovery import activate, snapshot, viewers
from library import group, release
from verify import ASSEMBLY, docker, fixture_url, main, publish_availability, wait_for, write_media


def check_stream(client, item, prefix):
    request = Request(f"{client.base}/Videos/{item}/stream?static=true",
                      headers={"Authorization": f'MediaBrowser Token="{client.token}"', "Range": "bytes=0-4095"})
    with urlopen(request, timeout=10) as response:
        assert response.status == 206 and response.read() == prefix


def run(args, root, container, base):
    app, users = viewers(base, ("Waiting", "Resuming", "Ahead", "Fresh"))
    lengths = [3, 7, 1, 2]
    first, held = 2, 5
    parts = [dict(release(930001 + i, title, "movie" if count == 1 else "tv",
                          "sequel" if i else "main", 930000 + i if i else None), episodes=count)
             for i, (count, title) in enumerate(zip(lengths, ["Spring", "Summer", "Crossing", "Autumn"], strict=True))]
    extra = dict(release(930099, "Interlude", "movie", "side-story", 930001), optional=True, episodes=1)
    storage = [parts[0], parts[3], extra, parts[2], parts[1]]
    guide = group(930001, "Seasons", [{"title": "Arcs", "releases": storage}], parts)
    guide.update(franchiseId="ryokan:" + uuid.uuid4().hex, routeLabel="First watch", curatedReleaseOrder=True,
                 metadataReleaseIds=[930001], optionalBranches=[{"title": "Extras", "releases": [extra]}])
    order = [storage.index(p) + 1 for p in parts]
    second = order[1]
    media = root / "media"
    write_media(root, container, storage)
    for p in parts:
        source, = (media / p["alias"]).glob("Season 01/*.mp4")
        for n in range(2, p["episodes"] + 1):
            if p != parts[1] or n not in (first, held):
                os.link(source, source.with_name(source.name.replace("E01", f"E{n:02d}")))

    def publish(catalog):
        pending = media / "catalog.tmp"
        pending.write_text(json.dumps({"schemaVersion": 1, "franchises": [catalog],
                                       "retirementRevision": 0, "retirements": []}))
        pending.replace(media / ".ryokan-franchises.json")

    # Enrol in the original slot order, then publish the editorial route.
    publish(dict(guide, route=[], routeLabel=None, curatedReleaseOrder=False))
    slots = {str(n): "required" for n in range(1, lengths[1] + 1)}
    slots[str(held)] = "held"
    publish_availability(container, media, {"kind": "ryokan-availability", "schemaVersion": 1,
        "generatedAt": int(time.time()), "releases": [dict(sourceProviderId=parts[1]["sourceProviderId"],
                                                          alias=parts[1]["alias"], episodes=slots)]})
    config = activate(app)
    series, = app.items("Series")
    sid = series["Id"]

    def episodes():
        items = app.items("Episode", ParentId=sid)
        result = {(row["ParentIndexNumber"], row["IndexNumber"]): row["Id"] for row in items}
        assert len(result) == len(items)
        return result

    ids = episodes()
    route = [(s, n) for s, length in zip(order, lengths) for n in range(1, length + 1)]
    missing = {(second, first), (second, held)}
    assert set(ids) == (set(route) - missing) | {(storage.index(extra) + 1, 1)}

    # Check the episode before the gap. A fresh Jellyfin server also creates
    # its shared transcode marker on this first stream, before concurrent reads.
    source, = (media / parts[1]["alias"]).glob("Season 01/*E01.mp4")
    with source.open("rb") as stream:
        check_stream(users["Waiting"][1], ids[second, 1], stream.read(4096))

    def played(name, key):
        uid, client = users[name]
        client.call(f"/UserPlayedItems/{ids[key]}?userId={uid}", "POST")

    for name in ("Waiting", "Resuming", "Ahead"):
        for key in route[:lengths[0] + 1]:
            played(name, key)
    for n in range(first + 1, held):
        played("Ahead", (second, n))
    uid, viewer = users["Resuming"]
    resume = ids[second, first + 1]
    viewer.call(f"/UserItems/{resume}/UserData?userId={uid}", "POST",
                {"PlaybackPositionTicks": 370000000, "IsFavorite": True})

    def checked(previous=None):
        health = app.call("/RyokanCompanion/Health")
        audit = health.get("playbackOrder")
        if (health["status"] == "Checked" and audit and audit["at"] != previous
                and audit["verified"] == 1 and not health["issues"]):
            return audit["at"]

    initial = snapshot(users, sid)
    watched = initial["Waiting", ids[second, 1]]
    assert watched["Played"] and watched["PlayCount"] and watched["LastPlayedDate"]
    saved_resume = initial["Resuming", resume]
    assert saved_resume["IsFavorite"] and saved_resume["PlaybackPositionTicks"] == 370000000
    publish(dict(guide, releaseOrder=[p["aniListId"] for p in [*parts, extra]]))
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=True), 204)
    app.run_task("RefreshLibrary")
    wait_for(checked, 120)
    assert episodes() == ids and snapshot(users, sid) == initial

    def verify(gap, waiting):
        available = route[:route.index((second, gap))] if gap else route
        expected = [ids[k] for k in available]
        print("Play All", len(expected), "next gap", gap, flush=True)
        for n in (first, held):
            info = app.call(f"/RyokanCompanion/Counter/{ids[second, n - 1]}")
            if (second, n) in ids:
                assert not info["nextGap"] and info["nextPlayable"] == n, info
            else:
                assert info["nextGap"] == "unavailable" and not info.get("nextPlayable"), info

        def check_viewer(name):
            user, client = users[name]
            shelf = client.call(f"/Shows/{sid}/Seasons?userId={user}")["Items"]
            assert [r["IndexNumber"] for r in shelf] == [*order, storage.index(extra) + 1]
            queue = client.call(f"/Shows/{sid}/Episodes?userId={user}&sortBy=SortName&isMissing=false")["Items"]
            assert [r["Id"] for r in queue] == expected, (name, len(queue), len(expected))
            target = {"Waiting": waiting, "Fresh": expected[0], "Resuming": resume,
                      "Ahead": ids.get((second, first))}[name]
            step = client.call("/RyokanCompanion/Guide/" + sid)["playback"]["next"]
            assert (step["itemId"].replace("-", "") if step and step["itemId"] else None) == target, (name, step)
            if not target:
                assert step["episode"] == gap and step["hold"], step
                if gap == held:
                    assert "review" in step["hold"].lower()
            if name == "Resuming":
                assert step["positionTicks"] == 370000000
                # A deliberate start past the first gap can continue up to the next stop.
                tail = route[route.index((second, first + 1)):]
                if (second, held) not in ids:
                    tail = tail[:tail.index((second, held))]
                rows = client.call(f"/Shows/{sid}/Episodes?userId={user}&startItemId={resume}&isMissing=false")
                assert [e["Id"] for e in rows["Items"]] == [ids[key] for key in tail]
            for scope in ("", "&seriesId=" + sid):
                rows = client.call(f"/Shows/NextUp?userId={user}" + scope)["Items"]
                found = [e["Id"] for e in rows if e["SeriesId"] == sid]
                assert found == ([target] if target and (scope or name != "Fresh") else []), (name, scope, found, target)
            rows = client.call(f"/UserItems/Resume?userId={user}&mediaTypes=Video")["Items"]
            assert [e["Id"] for e in rows if e["SeriesId"] == sid] == ([resume] if name == "Resuming" else [])

        with ThreadPoolExecutor(max_workers=len(users)) as pool:
            list(pool.map(check_viewer, users))

    def arrive(n):
        previous = wait_for(checked)
        saved = snapshot(users, sid)
        video = source.with_name(source.name.replace("E01", f"E{n:02d}"))
        os.link(source, video)
        app.call("/Library/Media/Updated", "POST", {"Updates": [
            {"Path": "/" + video.relative_to(root).as_posix(), "UpdateType": "Created"}]}, 204)
        item = wait_for(lambda: episodes().get((second, n)), 120)
        wait_for(lambda: checked(previous), 120)
        ids[second, n] = item
        assert episodes() == ids
        native = root / "config/plugins" / ASSEMBLY / "native-franchise/library"
        link, = native.rglob(f"S{second:02d}E{n:02d}.mp4")
        assert os.readlink(link) == "/" + video.relative_to(root).as_posix()
        current = snapshot(users, sid)
        assert saved.items() <= current.items()
        with video.open("rb") as stream:
            prefix = stream.read(4096)

        def stream_start(name):
            _, client = users[name]
            check_stream(client, item, prefix)
            data = current[name, item]
            assert not data["Played"] and data["PlayCount"] == data["PlaybackPositionTicks"] == 0

        with ThreadPoolExecutor(max_workers=len(users)) as pool:
            list(pool.map(stream_start, users))
        return item

    verify(first, None)
    recovered = arrive(first)
    verify(held, recovered)
    for n in range(first, held):
        played("Waiting", (second, n))
    verify(held, None)
    added = arrive(held)
    verify(None, added)
    saved = snapshot(users, sid)
    docker("restart", container)
    app.base = fixture_url(container)
    for _, client in users.values():
        client.base = app.base
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    wait_for(checked, 120)
    verify(None, added)
    assert episodes() == ids and saved == snapshot(users, sid)
    for n in range(held, lengths[1] + 1):
        played("Waiting", (second, n))
    verify(None, ids[order[2], 1])
    print("Verified both arrivals and restart for four independent viewers.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
