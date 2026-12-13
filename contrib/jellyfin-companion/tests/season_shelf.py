"""A late movie takes its published shelf position without renumbering playback."""
import json
import uuid

from library import ACTIVATE, PREPARE, group, release
from verify import GUID, Jellyfin, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    user = app.setup("Viewer", uuid.uuid4().hex)
    main_title = "KONOSUBA -God's blessing on this wonderful world!"
    parts = [release(id, title, fmt) for id, title, fmt in [
        (21202, main_title, "tv"), (21699, main_title + " 2", "tv"),
        (102976, main_title + "- Legend of Crimson", "movie"),
        (150075, "KONOSUBA -An Explosion on This Wonderful World!", "tv"), (136804, main_title + " 3", "tv")]]
    ids = [r["aniListId"] for r in parts]
    write_media(root, container, parts)
    movie = root / "media" / parts[2]["alias"]
    movie.rename(root / "late-movie")
    guide = group(ids[0], "KonoSuba", [{"title": "First watch", "releases": parts}], parts)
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
    # Older catalogs have no editorial order marker, even when they include releaseOrder.
    assert [row[0] for row in seasons()] == [*ids[:2], *ids[3:], ids[2]]
    guide["curatedReleaseOrder"] = True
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
    print("Verified the Jellyfin season shelf, stable item IDs, watched state, and 37-second resume point after a late movie.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
