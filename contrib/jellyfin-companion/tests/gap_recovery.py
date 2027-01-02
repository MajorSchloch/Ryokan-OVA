"""Add an intervening film and TV season after viewers have watched ahead."""
import json
import os
import uuid

from library import ACTIVATE, PREPARE, group, release
from verify import GUID, Jellyfin, docker, fixture_url, main, wait_for, write_media


def run(args, root, container, base):
    cases = []
    for key, name, kind in [(921000, "Crossing", "movie"), (922000, "Valley", "tv")]:
        start = dict(release(key, name + " Start", "tv", "prequel", key + 1), episodes=1)
        middle = dict(release(key + 1, name + " Bridge", kind, "sequel", key),
                      episodes=1 if kind == "movie" else 3, sourceProviderId=None, alias=None)
        last = dict(release(key + 2, name + " End", "tv", "sequel", key + 1), episodes=2)
        pieces = [start, middle, last]
        route = [middle, last] if kind == "movie" else [start]
        guide = group(key, name, [{"title": "Journey", "releases": pieces}], route)
        guide.update(franchiseId="ryokan:" + uuid.uuid4().hex, routeLabel="Release order",
                     metadataReleaseIds=[key])
        cases.append((guide, pieces, middle))
    exercise(root, container, base, cases, check_conflict=True)


def viewers(base, names):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    app.setup("Admin", uuid.uuid4().hex)
    users = {}
    for name in names:
        password = uuid.uuid4().hex
        user = app.call("/Users/New", "POST", {"Name": name, "Password": password})["Id"]
        viewer = Jellyfin(base, "Jellyfin Web", name)
        viewer.token = viewer.call("/Users/AuthenticateByName", "POST",
                                   {"Username": name, "Pw": password})["AccessToken"]
        users[name] = (user, viewer)
    return app, users


def activate(app):
    config = f"/Plugins/{GUID}/Configuration"
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=False), 204)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    for task in ("RefreshLibrary", PREPARE, ACTIVATE):
        app.run_task(task, seconds=150)
    return config


def snapshot(users, sid):
    # Jellyfin can replace its initial lookup Key with a season-based
    # lookup after restart. Compare every other field by viewer and item.
    return {(name, row["Id"]): {k: v for k, v in row["UserData"].items() if k != "Key"}
            for name, (uid, viewer) in users.items()
            for row in viewer.items("Episode", ParentId=sid, userId=uid)}


def exercise(root, container, base, cases, check_conflict=False):
    app, users = viewers(base, ("Finished", "Resuming", "Between", "Ahead", "Fresh"))
    media = root / "media"
    parts = [dict(p, alias=p["alias"] or p["title"]) for _, pieces, _ in cases for p in pieces]
    write_media(root, container, parts)
    for p in parts:
        video, = (media / p["alias"] / "Season 01").glob("*.mp4")
        for n in range(2, p["episodes"] + 1):
            os.link(video, video.with_name(video.name.replace("E01", f"E{n:02d}")))
    for _, _, middle in cases:
        (media / middle["title"]).rename(root / middle["title"])

    def publish():
        temporary = media / ".catalog.tmp"
        temporary.write_text(json.dumps({"schemaVersion": 1, "retirementRevision": 0, "retirements": [],
                                         "franchises": [g for g, _, _ in cases]}))
        temporary.replace(media / ".ryokan-franchises.json")

    publish()
    config = activate(app)
    shows = {row["Name"]: row["Id"] for row in app.items("Series")}

    def episodes(sid):
        return {(e["ParentIndexNumber"], e["IndexNumber"]): e["Id"]
                for e in app.items("Episode", ParentId=sid)}

    before = {}
    for g, pieces, middle in cases:
        sid = shows[g["title"]]
        ids = episodes(sid)
        boundary = pieces.index(middle)
        prior = ids[boundary, pieces[boundary - 1]["episodes"]]
        guide = app.call("/RyokanCompanion/Guide/" + sid)
        gap = guide["route"][boundary - 1]["afterSeason"]
        assert gap == app.call("/RyokanCompanion/Counter/" + prior)["afterSeason"]
        assert gap["missingReason"] == "Not added to Ryokan", gap
        for name, (uid, viewer) in users.items():
            for (season, n), item in ids.items():
                if name != "Fresh" and (season <= boundary or name == "Finished" or name == "Ahead" and n == 1):
                    viewer.call(f"/UserPlayedItems/{item}?userId={uid}", "POST")
            if name == "Resuming":
                viewer.call(f"/UserItems/{ids[boundary + 1, 1]}/UserData?userId={uid}", "POST",
                            {"PlaybackPositionTicks": 370000000, "IsFavorite": True})
        saved = snapshot(users, sid)
        assert saved["Finished", prior]["Played"] and saved["Finished", prior]["LastPlayedDate"]
        resume = saved["Resuming", ids[boundary + 1, 1]]
        assert resume["PlaybackPositionTicks"] == 370000000 and resume["IsFavorite"]
        before[sid] = ids, saved
        print(g["title"], "confirmed missing step before arrival", flush=True)

    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=True), 204)
    for g, pieces, middle in cases:
        (root / middle["title"]).rename(media / middle["title"])
        middle.update(alias=middle["title"], sourceProviderId=middle["aniListId"])
        if middle["format"] == "movie":
            # The publisher can list the original series after its sequels.
            g["releaseOrder"].append(g["releaseOrder"].pop(0))
    publish()
    app.run_task("RefreshLibrary", seconds=150)

    def verified():
        health = app.call("/RyokanCompanion/Health")
        audit = health.get("playbackOrder")
        return health["status"] == "Checked" and audit and audit["verified"] == len(cases) and not health["issues"]

    for g, pieces, middle in cases:
        sid = shows[g["title"]]
        wait_for(lambda: len(episodes(sid)) == sum(p["episodes"] for p in pieces), 150)
        wait_for(lambda: any(r["releaseId"] == middle["aniListId"] and r["itemId"]
                             for r in app.call("/RyokanCompanion/Guide/" + sid)["route"]), 90)
    wait_for(verified, 120)
    docker("restart", container)
    app.base = fixture_url(container)
    for _, viewer in users.values():
        viewer.base = app.base
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    app.run_task("RefreshLibrary", seconds=150)
    assert {row["Name"]: row["Id"] for row in app.items("Series")} == shows
    for g, pieces, middle in cases:
        sid = shows[g["title"]]
        ids = episodes(sid)
        old, progress = before[sid]
        assert old.items() <= ids.items()
        current = snapshot(users, sid)
        differences = [(k, v, current.get(k)) for k, v in progress.items() if v != current.get(k)]
        assert not differences, differences[:2]
        assert len(current) == len(users) * len(ids)
        for key, data in current.items():
            if key not in progress:
                assert not data["Played"] and data["PlayCount"] == data["PlaybackPositionTicks"] == 0
        boundary = pieces.index(middle)
        added = len(pieces)
        order = list(range(1, added))
        order.insert(boundary, added)
        guide = app.call("/RyokanCompanion/Guide/" + sid)
        actual = [r["releaseId"] for r in guide["route"]]
        print(g["title"], "guide after addition", actual, flush=True)
        assert actual[:added] == [p["aniListId"] for p in pieces]
        prior = ids[boundary, pieces[boundary - 1]["episodes"]]
        transition = app.call("/RyokanCompanion/Counter/" + prior)["afterSeason"]
        assert transition == guide["route"][boundary - 1]["afterSeason"]
        assert middle["title"] in transition["title"] and not transition.get("missing"), transition
        print("Counter", transition, flush=True)
        expected = [ids[k] for k in sorted(ids, key=lambda k: (order.index(k[0]), k[1]))]
        fresh, client = users["Fresh"]
        tail = client.call(f"/Shows/{sid}/Episodes?userId={fresh}&startItemId={prior}&isMissing=false")
        assert [e["Id"] for e in tail["Items"]] == expected[expected.index(prior):]
        for name, (uid, viewer) in users.items():
            shelf = viewer.call(f"/Shows/{sid}/Seasons?userId={uid}")["Items"]
            assert [r["IndexNumber"] for r in shelf] == order
            queue = viewer.call(f"/Shows/{sid}/Episodes?userId={uid}&sortBy=SortName&isMissing=false")["Items"]
            assert [e["Id"] for e in queue] == expected
            target = {"Finished": None, "Fresh": expected[0], "Between": ids[added, 1],
                      "Resuming": ids[boundary + 1, 1], "Ahead": ids.get((boundary + 1, 2))}[name]
            step = viewer.call("/RyokanCompanion/Guide/" + sid)["playback"]["next"]
            assert (step["itemId"].replace("-", "") if step and step["itemId"] else None) == target, (name, step)
            if name == "Resuming":
                assert step["positionTicks"] == 370000000
            for scope in ("", "&seriesId=" + sid):
                home = viewer.call(f"/Shows/NextUp?userId={uid}" + scope)["Items"]
                found = [e["Id"] for e in home if e["SeriesId"] == sid]
                assert found == ([target] if target and (scope or name != "Fresh") else []), (name, scope, found, target)
            resume = viewer.call(f"/UserItems/Resume?userId={uid}&mediaTypes=Video")["Items"]
            assert [e["Id"] for e in resume if e["SeriesId"] == sid] == ([target] if name == "Resuming" else [])
        assert current == snapshot(users, sid)
        print(g["title"], "verified playback order and progress for five viewers", flush=True)

        # A viewer can deliberately start the newly arrived release.
        uid, viewer = users["Ahead"]
        added_item = ids[added, 1]
        viewer.call(f"/UserItems/{added_item}/UserData?userId={uid}", "POST", {"PlaybackPositionTicks": 230000000})
        step = viewer.call("/RyokanCompanion/Guide/" + sid)["playback"]["next"]
        assert step["itemId"].replace("-", "") == added_item and step["positionTicks"] == 230000000
        assert viewer.call(f"/Shows/NextUp?userId={uid}&seriesId={sid}")["Items"][0]["Id"] == added_item
    wait_for(verified, 120)

    if check_conflict:
        # A later competing sequel invalidates the recovered order even
        # when the publisher still lists the same three consecutive IDs.
        g, pieces, middle = cases[0]
        sid = shows[g["title"]]
        rival = dict(release(923001, "A different path", "tv", "sequel", middle["aniListId"]),
                     sourceProviderId=None, alias=None)
        g["route"] = list(pieces)
        g["optionalBranches"] = [{"title": "Another route", "releases": [rival]}]
        g["releaseOrder"].append(rival["aniListId"])
        publish()
        app.run_task("RefreshLibrary")
        uid, viewer = users["Finished"]
        wait_for(lambda: viewer.call("/RyokanCompanion/Guide/" + sid)["optionalBranches"], 90)
        step = viewer.call("/RyokanCompanion/Guide/" + sid)["playback"]["next"]
        assert step["itemId"].replace("-", "") == episodes(sid)[3, 1], step
        assert [s["IndexNumber"] for s in viewer.call(f"/Shows/{sid}/Seasons?userId={uid}")["Items"]] == [1, 2, 3]
        print("Conflicting evidence withdrew the inferred order.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
