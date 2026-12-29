"""Verify display-only season numbers without changing Jellyfin's playback slots."""
import json
from pathlib import Path
import subprocess
import uuid

from library import ACTIVATE, PREPARE, group, release
from verify import Jellyfin, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    password = uuid.uuid4().hex
    user = app.setup("SeasonViewer", password)

    # The guide knows the first season, but only its sequels and a side story
    # have media. The third season's translated title has a dated source alias.
    original = dict(release(992101, "North", "ona", "prequel", 992102), sourceProviderId=None, alias=None)
    second = release(992102, "North 2", "ona", "sequel", 992101)
    third = dict(release(992103, "Aurora 3", "ona", "sequel", 992102), alias="North 3 (2025)")
    side = release(992104, "North 4", "ona", "side-story", 992103)
    # An explicit parent designation can stand alone without a complete chain.
    named = release(992201, "Harbor Season 3")
    later = release(992202, "Harbor 4th Season", "tv", "sequel", 992201)
    # Two sequels claim the same number. Neither is safe to promote to S3.
    one = dict(release(992301, "East", "tv", "prequel", 992302), sourceProviderId=None, alias=None)
    two = release(992302, "East 2", "tv", "sequel", 992301)
    fork = release(992303, "East 3", "tv", "sequel", 992302)
    rival = dict(release(992304, "Dawn 3", "tv", "sequel", 992302), alias="East 3 (2026)")
    local = [second, third, side, named, later, two, fork, rival]
    for entry in local:
        entry["episodes"] = 6
    # Keep the season label even at the last available file of an ongoing show.
    later.pop("episodes")
    write_media(root, container, local)
    guides = [group(owner["aniListId"], title, [{"title": "Releases", "releases": parts}], parts)
              for title, owner, parts in [
                  ("North", second, [original, second, third, side]),
                  ("Harbor", named, [named, later]),
                  ("East", two, [one, two, fork, rival])]]
    (root / "media/.ryokan-franchises.json").write_text(json.dumps({"schemaVersion": 1, "franchises": guides}))
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    for task in ("RefreshLibrary", PREPARE, ACTIVATE):
        app.run_task(task)

    web = Jellyfin(base, "Jellyfin Web", "season-web")
    web.token = web.call("/Users/AuthenticateByName", "POST",
                         {"Username": "SeasonViewer", "Pw": password})["AccessToken"]
    series = {s["Name"]: s["Id"] for s in app.items("Series")}
    north = {e["ParentIndexNumber"]: e["Id"] for e in app.items("Episode", ParentId=series["North"])}
    app.call(f"/UserPlayedItems/{north[1]}?userId={user}", "POST")
    app.call(f"/UserItems/{north[2]}/UserData?userId={user}", "POST",
             {"PlaybackPositionTicks": 370000000, "IsFavorite": True})

    def progress():
        return [app.call(f"/UserItems/{north[n]}/UserData?userId={user}") for n in (1, 2)]

    before = progress()
    assert before[0]["Played"] and before[1]["PlaybackPositionTicks"] == 370000000 and before[1]["IsFavorite"]
    latest = f"/Items/Latest?userId={user}&groupItems=false&limit=20"

    def cards(client):
        return {item["Id"]: item for played in ("false", "true") for item in client.call(latest + "&isPlayed=" + played)}

    native_cards, web_cards = cards(app), cards(web)
    assert set(series) == {"North", "Harbor", "East"}, series
    for title, expected in {
        "North": [(second, 2), (third, 3), (side, None)],
        "Harbor": [(named, 3), (later, 4)],
        "East": [(two, None), (fork, None), (rival, None)],
    }.items():
        parent = series[title]
        seasons = web.call(f"/Shows/{parent}/Seasons?userId={user}&fields=ProviderIds")["Items"]
        episodes = {e["SeasonId"]: e["Id"] for e in app.items("Episode", ParentId=parent)}
        assert len(seasons) == len(episodes) == len(expected)
        for slot, (season, (entry, number)) in enumerate(zip(seasons, expected), start=1):
            assert int(season["ProviderIds"]["AniList"]) == entry["aniListId"]
            season_id = season["Id"]
            episode_id = episodes[season_id]
            overview = f"/RyokanCompanion/Overview/{season_id}"
            counter = f"/RyokanCompanion/Counter/{episode_id}"
            web.call(overview, token="", expected=401)
            web.call(counter, token="", expected=401)
            summary = web.call(overview)["summary"]
            info = web.call(counter)
            assert summary["available"] == 1 and summary["total"] == info["total"] == entry.get("episodes")
            assert summary.get("label") == (f"Season {number}" if number else None), summary
            if number:
                assert info["seasonLabel"] == dict(series=title, slot=slot, number=number), info
            else:
                assert "seasonLabel" not in info, info

            # Only web cards use the display number. Native clients, item details
            # and the seasons used to build the playback queue keep the same slots.
            stored = web.call(f"/Items/{episode_id}?userId={user}")
            assert season["IndexNumber"] == stored["ParentIndexNumber"] == slot
            assert native_cards[episode_id]["ParentIndexNumber"] == slot
            assert web_cards[episode_id]["ParentIndexNumber"] == (number or slot)
            assert web_cards[episode_id]["SeasonId"] == stored["SeasonId"] == season_id
    assert progress() == before
    print("Verified display numbers, ambiguous sequels and unchanged native season slots.", flush=True)

    if args.playwright:
        subprocess.run(["node", str(Path(__file__).with_name("display_seasons_browser.cjs"))], check=True, text=True,
                       input=json.dumps(dict(base=base, password=password, item=north[2],
                                             season=web_cards[north[2]]["SeasonId"],
                                             playwright=str(args.playwright.resolve()),
                                             output=str(args.output.resolve()) if args.output else None)))


if __name__ == "__main__":
    main(run, install_current=True)
