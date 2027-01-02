"""Verify curated playback with stable physical slots, optional seasons and a late movie."""
import json
import os
from pathlib import Path
import subprocess
import uuid
from urllib.parse import urlencode

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, Jellyfin, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    admin = app.setup("FixtureAdmin", uuid.uuid4().hex)
    viewer_password = uuid.uuid4().hex
    user = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": viewer_password})["Id"]
    viewer = Jellyfin(base)
    viewer.token = viewer.call("/Users/AuthenticateByName", "POST", {"Username": "Viewer", "Pw": viewer_password})["AccessToken"]

    # One synthetic guide combines three common layouts: an attached alternate
    # ending, a movie imported after its sequel, and a standalone optional recap.
    first = release(510001, "First arc")
    ending = release(510002, "First arc 2nd Season - Alternate ending", "special", "alternate", 510001)
    movie = release(510003, "Bridge film", "movie", "sequel", 510001)
    second = release(510004, "Second arc", "tv", "sequel", 510003)
    recap = release(510005, "Recap", "movie", "recap", 510004)
    parts = [first, ending, movie, second, recap]
    for part in parts:
        part["episodes"] = 2 if part in (first, second) else 1
    ending["specialSource"] = {"parentId": 510001, "episode": 1, "title": "Alternate ending"}
    ending["optional"] = recap["optional"] = True
    recap["episodes"] = 2  # Only the first part has been imported.
    guide = group(510001, "Route fixture", [{"title": "All releases", "releases": parts}], [first, movie, second])
    guide["curatedReleaseOrder"] = True
    guide["optionalBranches"] = [{"title": "Optional on this route", "releases": [ending, recap]}]
    media = root / "media"
    write_media(root, container, [first, movie, second, recap])
    for part, title in ((movie, "Custom film title"), (recap, "Recap")):
        video, = (media / part["alias"]).glob("Season 01/*.mp4")
        video.with_suffix(".nfo").write_text(
            f"<episodedetails><title>{title}</title><season>1</season><episode>1</episode></episodedetails>"
        )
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

    def check_next(expected, missing=None, optional=None):
        response = viewer.call(f"/RyokanCompanion/Guide/{sid}")
        step = response["playback"]["next"]
        suggestions = response["optionalBeforeNext"]
        if optional is None:
            assert suggestions == [], suggestions
        else:
            suggestion, = suggestions
            assert suggestion["itemId"].replace("-", "") == optional
            assert suggestion["title"] == ending["specialSource"]["title"] and suggestion["format"] == "Special"
            runtime = viewer.call(f"/Items/{optional}?userId={user}")["RunTimeTicks"]
            assert suggestion["runtimeTicks"] == runtime > 0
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
    page = viewer.call(f"/RyokanCompanion/Guide/{sid}")
    stopped = viewer.call(f"/RyokanCompanion/Counter/{before[1, 2]}")["afterSeason"]
    assert stopped == page["route"][0]["afterSeason"], stopped
    assert not stopped.get("title") and stopped["missing"] == "Bridge film · Movie", stopped
    assert page["availableStart"]["itemId"].replace("-", "") == before[3, 1]
    viewer.call(f"/RyokanCompanion/Guide/{sid}/Play", "POST", expected=409)

    # A deliberate later start changes Next Up for this viewer only. Play All
    # from the beginning still ends at the unavailable film.
    viewer.call(f"/UserPlayedItems/{before[3, 1]}?userId={user}", "POST")
    check_next(before[3, 2])
    check_queue([before[3, 1], before[3, 2]])
    assert queue(sortBy="SortName", isMissing="false", limit=150) == [before[1, 1], before[1, 2]]
    viewer.call(f"/UserPlayedItems/{before[3, 2]}?userId={user}", "POST")
    check_next(None, missing=movie["title"])
    caught_up = viewer.call(f"/RyokanCompanion/Guide/{sid}")
    assert "watched everything available" in caught_up["playback"]["next"]["hold"]
    assert caught_up["availableStart"] is None
    for later in (before[3, 1], before[3, 2]):
        viewer.call(f"/UserPlayedItems/{later}?userId={user}", "DELETE")
    check_next(None, missing=movie["title"])

    for part in (movie, recap):
        (root / part["alias"]).rename(media / part["alias"])
    # The catalog now uses a saved franchise key. The installed layout must
    # keep its original identity, even when adding releases to that layout.
    original_key = guide["franchiseId"]
    guide["franchiseId"] = "ryokan:" + uuid.uuid4().hex
    (media / ".ryokan-franchises.json").write_text(json.dumps({"schemaVersion": 1, "franchises": [guide]}))
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=True), 204)
    app.run_task("RefreshLibrary")
    wait_for(lambda: len(episodes()) == 7 and len(app.items("Series")) == 1, 120)
    registry = root / "config/plugins" / ASSEMBLY / "native-franchise/library-groups.json"
    registered, = json.loads(registry.read_text())["groups"]
    assert registered["layout"]["franchiseId"] == original_key
    assert registered["guide"]["franchiseId"] == guide["franchiseId"]
    files, shelf = episodes(), seasons()
    order = viewer.call(f"/RyokanCompanion/Counter/{files[1, 2]}")
    assert order.get("afterSeason") == dict(title="Bridge film · Movie",
                                            optionalBefore=["Alternate ending · Optional special"]), order
    assert viewer.call(f"/RyokanCompanion/Guide/{sid}")["route"][0]["afterSeason"] == order["afterSeason"]

    def bonus_poster():
        images = app.call(f"/Items/{shelf[2]}/Images")
        return next((i["Path"] for i in images if i["ImageType"] == "Primary"
                     and i["Path"].startswith("/cache/ryokan-season-posters/")), None)

    optional_poster = wait_for(bonus_poster, 120)
    assert before.items() <= files.items() and initial_seasons.items() <= shelf.items()
    displayed = viewer.call(f"/Shows/{sid}/Seasons?userId={user}")["Items"]
    assert [s["IndexNumber"] for s in displayed] == [1, 2, 4, 3, 5]
    labels = {1: "First arc", 2: "Alternate ending · Optional special", 3: "Second arc",
              4: "Bridge film · Movie", 5: "Recap · Optional movie"}
    canonical = {1: "First arc", 2: "First arc (Specials)", 3: "Second arc",
                 4: "Bridge film (Movie)", 5: "Recap (Movie)"}
    for season in displayed:
        slot = season["IndexNumber"]
        assert season["Name"] == labels[slot], (season["Name"], labels[slot])
        # The metadata editor reads item details and must still see the stored name.
        assert viewer.call(f"/Items/{season['Id']}?userId={user}")["Name"] == canonical[slot]
    for episode in viewer.call(f"/Shows/{sid}/Episodes?userId={user}")["Items"]:
        assert episode["SeasonName"] == labels[episode["ParentIndexNumber"]]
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

    check_next(files[4, 1], optional=options[0])
    assert app.call(f"/RyokanCompanion/Guide/{sid}")["optionalBeforeNext"] == []
    if args.playwright:
        subprocess.run(["node", str(Path(__file__).with_name("optional_browser.cjs"))], check=True, text=True,
                       input=json.dumps(dict(base=base, series=sid, password=viewer_password, bonus=options[0],
                                             film=sequence[2], playwright=str(args.playwright.resolve()),
                                             output=str(args.output.resolve()) if args.output else None)))
    assert next_up(home=True, nextUpDateCutoff="2099-01-01T00:00:00Z") == []
    assert next_up(startIndex=1) == []
    # A resume on the main route takes priority only for the viewer who set it.
    viewer.call(f"/UserItems/{sequence[3]}/UserData?userId={user}", "POST", {"PlaybackPositionTicks": 230000000})
    check_next(sequence[3])
    # Even though the order check uses only stored columns, the episode
    # returned to Home must include the requesting viewer's playback data.
    home = viewer.call(f"/Shows/NextUp?userId={user}&enableUserData=true&limit=100")["Items"]
    resumed, = [e for e in home if e.get("SeriesId") == sid]
    assert resumed["Id"] == sequence[3] and resumed["UserData"]["PlaybackPositionTicks"] == 230000000
    assert next_up(enableResumable="false") == []
    admin_next = app.call(f"/Shows/NextUp?seriesId={sid}&userId={admin}")["Items"]
    assert [item["Id"] for item in admin_next] == [sequence[1]]
    viewer.call(f"/UserItems/{sequence[3]}/UserData?userId={user}", "POST", {"PlaybackPositionTicks": 0})
    check_next(files[4, 1], optional=options[0])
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
    # Watching the ending dismisses it without advancing the main route.
    app.call(f"/UserPlayedItems/{sequence[1]}?userId={admin}", "POST")
    before_ending = app.call(f"/RyokanCompanion/Guide/{sid}")
    assert [item["itemId"].replace("-", "") for item in before_ending["optionalBeforeNext"]] == [options[0]]
    app.call(f"/UserPlayedItems/{options[0]}?userId={admin}", "POST")
    after_ending = app.call(f"/RyokanCompanion/Guide/{sid}")
    assert after_ending["optionalBeforeNext"] == []
    assert after_ending["playback"]["next"]["itemId"].replace("-", "") == sequence[2]
    assert not progress(user, options[0])["Played"]
    # A sole optional special qualifies. A partial recap and a custom title keep their numbers.
    credentials = {"Name": "CardViewer", "Password": uuid.uuid4().hex}
    card_user = app.call("/Users/New", "POST", credentials)["Id"]
    web = Jellyfin(base, "Jellyfin Web")
    web.token = web.call("/Users/AuthenticateByName", "POST",
                         {"Username": credentials["Name"], "Pw": credentials["Password"]})["AccessToken"]
    for item in (options[0], options[1], sequence[2]):
        web.call(f"/UserItems/{item}/UserData?userId={card_user}", "POST", {"PlaybackPositionTicks": 370000000})
    for feed in (web.call(f"/UserItems/Resume?userId={card_user}&mediaTypes=Video")["Items"],
                 web.call(f"/Items/Latest?userId={card_user}&groupItems=false&limit=100")):
        rows = {e["Id"]: e for e in feed}
        bonus = rows[options[0]]
        assert bonus["Name"] == labels[2] and bonus.get("IndexNumber") is None
        for item, name, slot in ((options[1], "Recap", 5), (sequence[2], "Custom film title", 4)):
            row = rows[item]
            assert row["Name"] == name and row["ParentIndexNumber"] == slot and row["IndexNumber"] == 1

    # An unconfirmed branch must leave Jellyfin's ordinary episode list intact.
    ending.pop("optional")
    (media / ".ryokan-franchises.json").write_text(json.dumps({"schemaVersion": 1, "franchises": [guide]}))
    app.run_task("RefreshLibrary")
    wait_for(lambda: queue(startItemId=sequence[0], limit=150) == physical, 120)
    assert queue(adjacentTo=sequence[1]) == physical[:3]
    assert next_up() == [options[1]]
    def changed_poster():
        path = bonus_poster()
        return path if path != optional_poster else None

    plain_poster = wait_for(changed_poster, 120)
    ending["optional"] = True
    (media / ".ryokan-franchises.json").write_text(json.dumps({"schemaVersion": 1, "franchises": [guide]}))
    app.run_task("RefreshLibrary")
    wait_for(lambda: bonus_poster() == optional_poster, 120)
    # Two guide releases claim the same attachment. Don't imply either
    # identity or show an optional badge, even if both say optional.
    copy = dict(ending, aniListId=510006, title="Another ending", sourceProviderId=None, alias=None)
    parts.append(copy)
    guide["releaseOrder"].append(copy["aniListId"])
    (media / ".ryokan-franchises.json").write_text(json.dumps({"schemaVersion": 1, "franchises": [guide]}))
    app.run_task("RefreshLibrary")
    wait_for(lambda: copy["aniListId"] in json.loads(registry.read_text())["groups"][0]["guide"]["releaseOrder"], 120)
    shelf_by_number = {s["IndexNumber"]: s["Name"] for s in viewer.call(f"/Shows/{sid}/Seasons?userId={user}")["Items"]}
    assert shelf_by_number[2] == canonical[2]
    wait_for(lambda: bonus_poster() == plain_poster, 120)
    print("Verified curated Next Up, native queues, direct optional access, IDs and both viewers' progress.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
