"""Verify a sequel starts its saved franchise and keeps its slot when season one arrives."""
import json
import os
import uuid
import xml.etree.ElementTree as ET

from library import ACTIVATE, PREPARE, group, release
from verify import GUID, Jellyfin, main, wait_for, write_media


def saved_group(owner, title, parts):
    guide = group(owner["aniListId"], title, [{"title": "Releases", "releases": parts}], [owner])
    guide["franchiseId"] = "ryokan:" + uuid.uuid4().hex
    return guide


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    user = app.setup("Viewer", uuid.uuid4().hex)
    prequel = release(720001, "An Adventure", "tv", "prequel", 720002)
    recap = release(720003, "An Adventure -Recap-", "movie", "recap", 720001)
    for outside in (prequel, recap):
        outside.update(alias=None, sourceProviderId=None)
    sequel = release(720002, "An Adventure Season 2 -Across the Water-", "tv", "sequel", 720001)
    sequel["episodes"] = 2
    later = release(720004, "An Adventure: The Finale", "movie", "sequel", 720002)
    other = release(-710001, "Other Show Season 3")
    standalone = release(710002, "Unrelated Show")
    side = release(710003, "Branch Show Season 2", "tv", "side-story")
    branch = saved_group(side, "Branch Show", [side])
    story = saved_group(recap, "An Adventure", [prequel, recap, sequel, later])
    # A higher-ranked release with an NFO but no indexed media cannot supply the group's metadata.
    story["metadataReleaseIds"] = [later["aniListId"], sequel["aniListId"]]
    single = saved_group(standalone, "Unrelated Show", [standalone])
    media = root / "media"
    write_media(root, container, [sequel, standalone, side])

    def enrich(part, year):
        source = media / part["alias"] / "tvshow.nfo"
        xml = ET.parse(source)
        ET.SubElement(xml.getroot(), "year").text = str(year)
        ET.SubElement(xml.getroot(), "plot").text = part["title"] + " synopsis"
        xml.write(source, encoding="utf-8")

    def has_source(key, part, year):
        item = app.call(f"/Items/{key}?userId={user}")
        return (item["ProviderIds"].get("AniList") == str(part["aniListId"])
                and item.get("ProductionYear") == year and item.get("Overview") == part["title"] + " synopsis")

    enrich(sequel, 2022)
    season = media / sequel["alias"] / "Season 01"
    video, = season.glob("*.mp4")
    os.link(video, season / video.name.replace("E01", "E02"))

    def publish(*guides):
        path = media / ".ryokan-franchises.json"
        temporary = path.with_suffix(".tmp")
        temporary.write_text(json.dumps({"schemaVersion": 1, "franchises": guides}))
        temporary.replace(path)

    def automatic(value):
        path = f"/Plugins/{GUID}/Configuration"
        app.call(path, "POST", dict(app.call(path), EnableAutomaticUpdates=value), 204)

    def shows():
        return {s["Name"]: s["Id"] for s in app.items("Series")}

    def episodes(parent):
        return [e["Id"] for e in sorted(app.items("Episode", ParentId=parent), key=lambda e: e["IndexNumber"])]

    def shelf(series):
        return app.call(f"/Shows/{series}/Seasons?userId={user}&fields=ProviderIds")["Items"]

    def progress(item):
        data = app.call(f"/UserItems/{item}/UserData?userId={user}")
        return tuple(data.get(k) for k in ("Played", "PlaybackPositionTicks", "PlayCount", "IsFavorite"))

    publish(story, single, branch)
    automatic(False)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []} for k in ("Series", "Season", "Episode")]}}, 204)
    app.run_task("RefreshLibrary")
    original = shows()
    watched, resumed = episodes(original[sequel["title"]])
    app.call(f"/UserPlayedItems/{watched}?userId={user}", "POST")
    app.call(f"/UserItems/{resumed}/UserData?userId={user}", "POST",
             {"PlaybackPositionTicks": 370000000, "IsFavorite": True})
    saved = [progress(watched), progress(resumed)]
    assert saved[0][0] and saved[1][1] == 370000000

    # A follow can have metadata before it has any playable episodes.
    future = media / later["alias"]
    future.mkdir()
    (future / "tvshow.nfo").write_text(
        f'<tvshow><title>{later["title"]}</title><uniqueid type="AniList">{later["aniListId"]}</uniqueid></tvshow>')
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    series = shows()["An Adventure"]
    assert has_source(series, sequel, 2022)
    current = shows()
    assert current["Unrelated Show"] == original["Unrelated Show"]
    assert current[side["title"]] == original[side["title"]]
    assert sequel["title"] not in current
    row, = shelf(series)
    assert row["Name"] == "Season 2 – Across the Water" and row["ProviderIds"]["AniList"] == "720002"
    assert row["IndexNumber"] == 2
    assert {e["ParentIndexNumber"] for e in app.items("Episode", ParentId=series)} == {2}
    native = episodes(row["Id"])
    assert [progress(item) for item in native] == saved
    step = app.call(f"/RyokanCompanion/Guide/{series}")["playback"]["next"]
    assert step["itemId"].replace("-", "") == native[1] and step["positionTicks"] == 370000000

    # One new release joins the existing franchise, another starts its own group automatically.
    write_media(root, container, [later, other])
    source = media / other["alias"] / "tvshow.nfo"
    xml = ET.parse(source)
    xml.find("uniqueid").set("type", "MyAnimeList")
    xml.find("uniqueid").text = "710001"
    xml.write(source, encoding="utf-8")
    third = saved_group(other, "Other Show", [other])
    third["metadataReleaseIds"] = []
    story["metadataReleaseIds"] = [sequel["aniListId"]]
    publish(story, single, branch, third)
    automatic(True)
    app.run_task("RefreshLibrary")
    wait_for(lambda: "Other Show" in shows() and len(shelf(series)) == 2 and len(app.items("Series")) == 4, 120)
    current = shows()
    assert current["An Adventure"] == series and current["Unrelated Show"] == original["Unrelated Show"]
    assert [(s["Name"], s["IndexNumber"]) for s in shelf(current["Other Show"])] == [("Season 3", 3)]
    assert "MyAnimeList" not in app.call(f"/Items/{current['Other Show']}?userId={user}")["ProviderIds"]
    assert has_source(series, sequel, 2022)
    first, added = shelf(series)
    assert first["Id"] == row["Id"] and first["Name"] == row["Name"]
    assert added["ProviderIds"]["AniList"] == "720004" and len(episodes(added["Id"])) == 1
    assert episodes(first["Id"]) == native and [progress(item) for item in native] == saved
    assert app.call(f"/RyokanCompanion/Guide/{series}")["playback"]["next"] == step
    assert len(app.items("Episode")) == 6

    # Leave the unowned recap as catalog owner. The new viewer should start with the actual first season.
    prequel.update(alias=prequel["title"], sourceProviderId=prequel["aniListId"], episodes=1)
    # A provider refresh can change source metadata after the previous binding.
    # The receipt still verifies the original, untouched grouped details.
    source = media / sequel["alias"] / "tvshow.nfo"
    xml = ET.parse(source)
    ET.SubElement(xml.getroot(), "rating").text = "8.5"
    xml.write(source, encoding="utf-8")
    write_media(root, container, [prequel])
    enrich(prequel, 2020)
    story["metadataReleaseIds"].insert(0, prequel["aniListId"])
    third["metadataReleaseIds"] = [other["aniListId"]]
    publish(story, single, branch, third)
    app.run_task("RefreshLibrary")
    wait_for(lambda: len(shelf(series)) == 3 and len(app.items("Series")) == 4, 120)
    wait_for(lambda: has_source(series, prequel, 2020), 120)
    wait_for(lambda: app.call(f"/Items/{current['Other Show']}?userId={user}")["ProviderIds"].get("MyAnimeList") == "710001", 120)
    assert shows() == current and current[side["title"]] == original[side["title"]]
    opening, middle, movie = shelf(series)
    assert opening["IndexNumber"] == 1 and opening["ProviderIds"]["AniList"] == "720001"
    assert middle["IndexNumber"] == 2 and middle["Id"] == row["Id"] and middle["Name"] == row["Name"]
    assert movie["Id"] == added["Id"] and movie["IndexNumber"] == added["IndexNumber"]
    assert len(app.items("Episode")) == 7 and episodes(middle["Id"]) == native
    assert [progress(item) for item in native] == saved
    assert app.call(f"/RyokanCompanion/Guide/{series}")["playback"]["next"] == step
    opening_episode, = episodes(opening["Id"])
    account = {"Name": "NewViewer", "Password": uuid.uuid4().hex}
    app.call("/Users/New", "POST", account)
    viewer = Jellyfin(base)
    login = viewer.call("/Users/AuthenticateByName", "POST",
                        {"Username": account["Name"], "Pw": account["Password"]})
    viewer.token = login["AccessToken"]
    first_step = viewer.call(f"/RyokanCompanion/Guide/{series}")["playback"]["next"]
    assert first_step["itemId"].replace("-", "") == opening_episode and first_step["positionTicks"] == 0
    viewer.call(f"/UserPlayedItems/{opening_episode}?userId={login['User']['Id']}", "POST")
    second_step = viewer.call(f"/RyokanCompanion/Guide/{series}")["playback"]["next"]
    assert second_step["itemId"].replace("-", "") == native[0]
    print("Verified a lone sequel, a later movie, a late first season, two viewers and an ungrouped side story.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
