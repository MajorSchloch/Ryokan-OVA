"""Verify curated playback with stable physical slots, optional seasons and a late movie."""
import json
import os
import uuid
from urllib.parse import urlencode

from library import ACTIVATE, PREPARE, group, release
from verify import GUID, Jellyfin, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    admin = app.setup("FixtureAdmin", uuid.uuid4().hex)
    password = uuid.uuid4().hex
    user = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": password})["Id"]
    viewer = Jellyfin(base)
    viewer.token = viewer.call("/Users/AuthenticateByName", "POST", {"Username": "Viewer", "Pw": password})["AccessToken"]

    # One synthetic guide combines three common layouts: an attached alternate
    # ending, a movie imported after its sequel, and a standalone optional recap.
    first = release(510001, "First arc")
    ending = release(510002, "Alternate ending", "special", "alternate", 510001)
    movie = release(510003, "Bridge film", "movie", "sequel", 510001)
    second = release(510004, "Second arc", "tv", "sequel", 510003)
    recap = release(510005, "Recap", "movie", "recap", 510004)
    parts = [first, ending, movie, second, recap]
    for part in parts:
        part["episodes"] = 2 if part in (first, second) else 1
    ending["specialSource"] = {"parentId": 510001, "episode": 1, "title": ending["title"]}
    ending["optional"] = recap["optional"] = True
    guide = group(510001, "Route fixture", [{"title": "All releases", "releases": parts}], [first, movie, second])
    guide["curatedReleaseOrder"] = True
    guide["optionalBranches"] = [{"title": "Optional on this route", "releases": [ending, recap]}]
    media = root / "media"
    write_media(root, container, [first, movie, second, recap])
    for part in (first, second):
        folder = media / part["alias"] / "Season 01"
        video, = folder.glob("*.mp4")
        os.link(video, folder / video.name.replace("E01", "E02"))
    special = media / first["alias"] / "Specials" / "Alternate ending S00E01.mp4"
    special.parent.mkdir()
    os.link(next((media / first["alias"] / "Season 01").glob("*.mp4")), special)
    special.with_suffix(".nfo").write_text(
        "<episodedetails><title>Alternate ending</title><season>0</season><episode>1</episode></episodedetails>"
    )
    for part in (movie, recap):
        (media / part["alias"]).rename(root / part["alias"])
    (media / ".ryokan-franchises.json").write_text(json.dumps({"schemaVersion": 1, "franchises": [guide]}))
    config = f"/Plugins/{GUID}/Configuration"
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=False), 204)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []} for k in ("Series", "Season", "Episode")]}}, 204)
    app.run_task("RefreshLibrary")
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    series, = app.items("Series")
    sid = series["Id"]

    def episodes():
        return {(e["ParentIndexNumber"], e["IndexNumber"]): e["Id"] for e in app.items("Episode", ParentId=sid)}

    def seasons():
        return {s["IndexNumber"]: s["Id"] for s in app.items("Season", ParentId=sid)}

    def progress(uid, item):
        data = app.call(f"/UserItems/{item}/UserData?userId={uid}")
        return {k: data.get(k) for k in ("Played", "PlayCount", "LastPlayedDate", "PlaybackPositionTicks", "IsFavorite")}

    def queue(**options):
        result = viewer.call(f"/Shows/{sid}/Episodes?" + urlencode(dict(userId=user, **options)))
        return [e["Id"] for e in result["Items"]]

    def next_up(home=False, **filters):
        options = {"userId": user, "limit": 100, **filters}
        if not home:
            options["seriesId"] = sid
        items = viewer.call("/Shows/NextUp?" + urlencode(options))["Items"]
        return [item["Id"] for item in items if item.get("SeriesId") == sid]

    def check_next(expected, missing=None):
        step = viewer.call(f"/RyokanCompanion/Guide/{sid}")["playback"]["next"]
        if missing:
            assert step and step["title"] == missing and step["hold"] and not step["itemId"], step
        else:
            assert (step["itemId"].replace("-", "") if step else None) == expected, step
        target = [expected] if expected else []
        series_next, home_next = next_up(), next_up(home=True)
        assert series_next == home_next == target, (series_next, home_next, target)

    def check_queue(remaining):
        current = remaining[0]
        playlist = queue(startItemId=current, isMissing="false", limit=150)
        assert playlist == remaining, (playlist, remaining)
        adjacent = queue(adjacentTo=current, limit=3)
        assert adjacent[adjacent.index(current):] == remaining[:2], adjacent

    before, initial_seasons = episodes(), seasons()
    assert set(before) == {(1, 1), (1, 2), (2, 1), (3, 1), (3, 2)}
    app.call(f"/UserPlayedItems/{before[1, 1]}?userId={admin}", "POST")
    app.call(f"/UserItems/{before[2, 1]}/UserData?userId={admin}", "POST",
             {"PlaybackPositionTicks": 370000000, "IsFavorite": True})
    saved = {item: progress(admin, item) for item in before.values()}
    assert saved[before[1, 1]]["Played"] and saved[before[2, 1]]["PlaybackPositionTicks"] == 370000000

    # Neither the optional ending nor the later arc may fill the gap.
    check_queue([before[1, 1], before[1, 2]])
    viewer.call(f"/UserPlayedItems/{before[1, 1]}?userId={user}", "POST")
    check_next(before[1, 2])
    check_queue([before[1, 2]])
    viewer.call(f"/UserPlayedItems/{before[1, 2]}?userId={user}", "POST")
    check_next(None, missing=movie["title"])

    for part in (movie, recap):
        (root / part["alias"]).rename(media / part["alias"])
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=True), 204)
    app.run_task("RefreshLibrary")
    wait_for(lambda: len(episodes()) == 7 and len(app.items("Series")) == 1, 120)
    files, shelf = episodes(), seasons()
    assert before.items() <= files.items() and initial_seasons.items() <= shelf.items()
    assert [s["IndexNumber"] for s in viewer.call(f"/Shows/{sid}/Seasons?userId={user}")["Items"]] == [1, 2, 4, 3, 5]
    sequence = [files[1, 1], files[1, 2], files[4, 1], files[3, 1], files[3, 2]]
    options = [files[2, 1], files[5, 1]]
    branches = viewer.call(f"/RyokanCompanion/Guide/{sid}")["optionalBranches"]
    assert [entry["itemId"].replace("-", "") for entry in branches[0]["releases"]] == [options[0], shelf[5]]
    for slot in (2, 5):
        assert queue(seasonId=shelf[slot]) == [files[slot, 1]]
        assert queue(season=slot) == [files[slot, 1]]
        check_queue([files[slot, 1]])
    assert queue(seasonId=shelf[3]) == sequence[-2:]
    assert queue(sortBy="SortName", isMissing="false", limit=150) == sequence
    physical = [files[slot] for slot in sorted(files)]
    assert queue() == queue(isMissing="false") == physical
    assert queue(adjacentTo=uuid.UUID(int=0), limit=3) == physical[:3]
    assert queue(sortBy="PremiereDate", startItemId=sequence[1]) == physical[1:]
    assert set(queue(sortBy="Random")) == set(physical)
    page = viewer.call(f"/Shows/{sid}/Episodes?userId={user}&startItemId={sequence[1]}&startIndex=1&limit=2"
                       "&enableUserData=false&enableImages=false")
    assert page["StartIndex"] == 1 and page["TotalRecordCount"] == 4, page
    assert [item["Id"] for item in page["Items"]] == sequence[2:4]
    assert all(not item.get("UserData") and not item.get("Path") for item in page["Items"])

    password = uuid.uuid4().hex
    denied = app.call("/Users/New", "POST", {"Name": "Restricted", "Password": password})
    policy = dict(denied["Policy"], EnableAllFolders=False, EnabledFolders=[])
    app.call(f"/Users/{denied['Id']}/Policy", "POST", policy, 204)
    token = app.call("/Users/AuthenticateByName", "POST", {"Username": "Restricted", "Pw": password}, token="")["AccessToken"]
    app.call(f"/Shows/{sid}/Episodes?startItemId={sequence[1]}&limit=2", expected=404, token=token)
    assert not app.call(f"/Shows/NextUp?seriesId={sid}", token=token)["Items"]

    check_next(files[4, 1])
    assert next_up(home=True, nextUpDateCutoff="2099-01-01T00:00:00Z") == []
    assert next_up(startIndex=1) == []
    # A resume on the main route takes priority only for the viewer who set it.
    viewer.call(f"/UserItems/{sequence[3]}/UserData?userId={user}", "POST", {"PlaybackPositionTicks": 230000000})
    check_next(sequence[3])
    assert next_up(enableResumable="false") == []
    admin_next = app.call(f"/Shows/NextUp?seriesId={sid}&userId={admin}")["Items"]
    assert [item["Id"] for item in admin_next] == [sequence[1]]
    viewer.call(f"/UserItems/{sequence[3]}/UserData?userId={user}", "POST", {"PlaybackPositionTicks": 0})
    check_next(files[4, 1])
    check_queue(sequence)
    check_queue(sequence[1:])
    for i, current in enumerate(sequence[2:], start=2):
        remaining = sequence[i:]
        check_queue(remaining)
        viewer.call(f"/UserPlayedItems/{current}?userId={user}", "POST")
        check_next(remaining[1] if len(remaining) > 1 else None)

    assert all(not progress(user, item)["Played"] for item in options)
    watched = {item: progress(user, item) for item in files.values()}
    app.run_task("RefreshLibrary")
    assert episodes() == files and seasons() == shelf
    assert saved == {item: progress(admin, item) for item in before.values()}
    assert watched == {item: progress(user, item) for item in files.values()}
    check_next(None)
    # An unconfirmed branch must leave Jellyfin's ordinary episode list intact.
    ending.pop("optional")
    (media / ".ryokan-franchises.json").write_text(json.dumps({"schemaVersion": 1, "franchises": [guide]}))
    app.run_task("RefreshLibrary")
    wait_for(lambda: queue(startItemId=sequence[0], limit=150) == physical, 120)
    assert queue(adjacentTo=sequence[1]) == physical[:3]
    assert next_up() == [options[1]]
    print("Verified curated Next Up, native queues, direct optional access, IDs and both viewers' progress.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
