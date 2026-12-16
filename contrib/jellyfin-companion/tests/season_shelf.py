"""A late movie takes its published shelf position without renumbering playback."""
import json
from pathlib import Path
import subprocess
import uuid
import xml.etree.ElementTree as ET

from library import ACTIVATE, PREPARE, group, release
from verify import GUID, Jellyfin, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    user = app.setup("FixtureAdmin", uuid.uuid4().hex)
    main_title = "KONOSUBA -God's blessing on this wonderful world!"
    parts = [release(id, title, fmt) for id, title, fmt in [
        (21202, main_title, "tv"), (21699, main_title + " 2", "tv"),
        (102976, main_title + "- Legend of Crimson", "movie"),
        (150075, "KONOSUBA -An Explosion on This Wonderful World!", "tv"), (136804, main_title + " 3", "tv")]]
    ids = [r["aniListId"] for r in parts]
    for part in parts:
        part["episodes"] = 1
    write_media(root, container, parts)
    movie = root / "media" / parts[2]["alias"]
    video, = movie.glob("Season 01/*.mp4")
    metadata = ET.Element("episodedetails")
    ET.SubElement(metadata, "title").text = parts[2]["title"]
    ET.SubElement(metadata, "episode").text = "1"
    ET.SubElement(metadata, "season").text = "1"
    ET.ElementTree(metadata).write(video.with_suffix(".nfo"), encoding="utf-8")
    movie.rename(root / "late-movie")
    guide = group(ids[0], main_title, [{"title": "First watch", "releases": parts}], parts)
    catalog = root / "media/.ryokan-franchises.json"

    def publish():
        temp = catalog.with_suffix(".tmp")
        temp.write_text(json.dumps({"schemaVersion": 1, "franchises": [guide]}))
        temp.replace(catalog)

    def automatic(value):
        path = f"/Plugins/{GUID}/Configuration"
        app.call(path, "POST", dict(app.call(path), EnableAutomaticUpdates=value), 204)

    publish()
    automatic(False)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []} for k in ("Series", "Season", "Episode")]}}, 204)
    app.run_task("RefreshLibrary")
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    series, = app.items("Series")
    shelf = f"/Shows/{series['Id']}/Seasons?userId={user}&fields=ProviderIds"

    def seasons(extra=""):
        result = app.call(shelf + extra)
        assert result["TotalRecordCount"] == len(result["Items"])
        return [(int(s["ProviderIds"]["AniList"]), s["Id"], s["IndexNumber"]) for s in result["Items"]]

    def episodes():
        return {e["ParentIndexNumber"]: e["Id"] for e in app.items("Episode", ParentId=series["Id"])}

    def progress(episode):
        data = app.call(f"/UserItems/{episode}/UserData?userId={user}")
        return {k: data.get(k) for k in ("Played", "PlaybackPositionTicks", "PlayCount", "IsFavorite")}

    before = seasons()
    assert [row[0] for row in before] == [ids[0], ids[1], ids[3], ids[4]]
    previous = episodes()
    app.call(f"/UserPlayedItems/{previous[2]}?userId={user}", "POST")
    app.call(f"/UserItems/{previous[4]}/UserData?userId={user}", "POST",
             {"PlaybackPositionTicks": 370000000, "IsFavorite": True})
    watched, resumed = progress(previous[2]), progress(previous[4])
    assert watched["Played"] and resumed["PlaybackPositionTicks"] == 370000000

    (root / "late-movie").rename(movie)
    automatic(True)
    app.run_task("RefreshLibrary")
    wait_for(lambda: len(seasons()) == 5 and len(app.items("Series")) == 1, 120)
    wait_for(lambda: any(i["kind"] == "Export" and i["review"] for i in app.call("/RyokanCompanion/Health")["issues"]))
    # Older catalogs have no editorial order marker, even when they include releaseOrder.
    assert [row[0] for row in seasons()] == [*ids[:2], *ids[3:], ids[2]]
    guide["curatedReleaseOrder"] = True
    guide["title"] = "KonoSuba"  # A newer guide can name an existing parent more concisely.
    publish()
    app.run_task("RefreshLibrary")
    wait_for(lambda: [row[0] for row in seasons()] == ids, 120)
    assert [row[2] for row in seasons()] == [1, 2, 5, 3, 4]
    assert [row["Name"] for row in app.call(shelf)["Items"]] == [
        "Season 1", "Season 2", "Legend of Crimson · Movie", "An Explosion on This Wonderful World!", "Season 3"]
    assert app.call(f"/Items/{previous[4]}?userId={user}")["SeasonName"] == "Season 3"
    assert [row for row in seasons() if row[0] != ids[2]] == before
    assert seasons("&sortBy=IndexNumber") == sorted(seasons(), key=lambda row: row[2])
    assert all(episodes()[slot] == item for slot, item in previous.items())
    assert progress(previous[2]) == watched and progress(previous[4]) == resumed
    password = uuid.uuid4().hex
    viewer = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": password})["Id"]
    web = Jellyfin(base, "Jellyfin Web")
    web.token = web.call("/Users/AuthenticateByName", "POST", {"Username": "Viewer", "Pw": password})["AccessToken"]
    film = episodes()[5]
    film_season = next(item for provider, item, _ in seasons() if provider == ids[2])
    latest = (f"/Items/Latest?userId={viewer}", f"/Users/{viewer}/Items/Latest?limit=20")

    # A single franchise can arrive as three different DTO types. Keep the
    # native IDs and the viewer's grouping choice on both routes.
    for path in latest:
        for client in (app, web):
            parent, = client.call(path + "&groupItems=true")
            assert (parent["Type"], parent["Id"], parent["Name"]) == ("Series", series["Id"], "KonoSuba")
            rows = {r["Id"]: r for r in client.call(path + "&groupItems=false")}
            assert set(rows) == set(previous.values()) | {film}
            tv = rows[previous[2]]
            assert tv["SeriesName"] == "KonoSuba" and tv["SeasonName"] == "Season 2"
            assert tv["ParentIndexNumber"] == 2 and tv["IndexNumber"] == 1
            single = rows[film]
            assert single["SeriesName"] == "KonoSuba" and single["Name"] == "Legend of Crimson · Movie"
            assert single["SeasonId"] == film_season and single["SeriesId"] == series["Id"]
            if client is web:
                assert single.get("ParentIndexNumber") is None and single.get("IndexNumber") is None
            else:
                assert single["ParentIndexNumber"] == 5 and single["IndexNumber"] == 1

    def card(path, client):
        url = path + "?userId=" + viewer
        if path.endswith("/Resume"):
            url += "&mediaTypes=Video"
        return next(i for i in client.call(url)["Items"] if i.get("SeriesId") == series["Id"] and i["Type"] == "Episode")

    def check_movie(path):
        for client in (app, web):
            row = card(path, client)
            assert row["Id"] == film and row["SeriesName"] == "KonoSuba", (row["Name"], row["SeriesName"])
            assert row["Name"] == row["SeasonName"] == "Legend of Crimson · Movie", row["Name"]
            if client is web:
                assert row.get("ParentIndexNumber") is None and row.get("IndexNumber") is None
            else:
                assert row["ParentIndexNumber"] == 5 and row["IndexNumber"] == 1
            if path.endswith("/Resume"):
                assert row["UserData"]["PlaybackPositionTicks"] == 370000000

    def browser(resume):
        if args.playwright:
            subprocess.run(["node", str(Path(__file__).with_name("cards_browser.cjs"))], check=True, text=True,
                           input=json.dumps(dict(base=base, series=series["Id"], password=password, film=film,
                                                 season=film_season, resume=resume, playwright=str(args.playwright.resolve()),
                                                 output=str(args.output.resolve()) if args.output else None)))

    app.call(f"/UserPlayedItems/{previous[1]}?userId={viewer}", "POST")
    for client in (app, web):
        normal = card("/Shows/NextUp", client)
        assert normal["Id"] == previous[2] and normal["ParentIndexNumber"] == 2 and normal["IndexNumber"] == 1
        assert normal["Name"] == app.call(f"/Items/{previous[2]}?userId={viewer}")["Name"]
        assert normal["SeriesName"] == "KonoSuba"
    app.call(f"/UserPlayedItems/{previous[2]}?userId={viewer}", "POST")
    check_movie("/Shows/NextUp")

    # Leave only the film unwatched so Recently Added groups it as a season.
    for slot in (3, 4):
        app.call(f"/UserPlayedItems/{previous[slot]}?userId={viewer}", "POST")
    config = app.call(f"/Users/{viewer}")["Configuration"]
    app.call(f"/Users/Configuration?userId={viewer}", "POST", dict(config, HidePlayedInLatest=True), 204)
    for path in latest:
        for client in (app, web):
            season, = client.call(path + "&groupItems=true&isPlayed=false")
            assert (season["Type"], season["Id"], season["IndexNumber"]) == ("Season", film_season, 5)
            assert season["Name"] == "Legend of Crimson · Movie" and season["SeriesName"] == "KonoSuba"
            assert season["SeriesId"] == series["Id"]
    assert web.call(f"/Items/{series['Id']}?userId={viewer}")["Name"] == main_title
    assert web.call(f"/Items/{film_season}?userId={viewer}")["Name"] == parts[2]["title"] + " (Movie)"
    browser(False)
    app.call(f"/UserItems/{film}/UserData?userId={viewer}", "POST", {"PlaybackPositionTicks": 370000000})
    check_movie("/UserItems/Resume")
    check_movie(f"/Users/{viewer}/Items/Resume")
    stored = web.call(f"/Items/{film}?userId={viewer}")
    assert stored["Name"] == parts[2]["title"] and stored["SeriesName"] == main_title
    assert stored["ParentIndexNumber"] == 5 and stored["IndexNumber"] == 1
    assert stored["UserData"]["PlaybackPositionTicks"] == 370000000
    browser(True)
    assert progress(previous[2]) == watched and progress(previous[4]) == resumed
    print("Verified movie and TV cards, native slots, original metadata and the resume position.", flush=True)
    print("Verified the Jellyfin season shelf, stable item IDs, watched state, and 37-second resume point after a late movie.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
