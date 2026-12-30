"""Verify the player counter against actual grouped and standalone Jellyfin episodes."""
import json
import os
from pathlib import Path
import subprocess
import time
import uuid

from library import ACTIVATE, PREPARE, group, release
from verify import Jellyfin, main, publish_availability, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    password = uuid.uuid4().hex
    user = app.setup("CounterViewer", password)
    show = release(981001, "Northern Lights")
    combined = release(20918, "Voyage", "ona", "sequel", 981001)
    film = release(981002, "Afterglow", "movie", "sequel", 20918)
    show["episodes"], combined["episodes"], film["episodes"] = 12, 4, 1
    extra = release(981006, "Interlude", "ova", "side-story", 981001)
    extra["episodes"], extra["optional"] = 1, True
    parts = [show, extra, combined, film]
    standalone = release(981003, "Harbor")
    solo = release(981004, "Sea Glass")
    bonus = release(981005, "Shore", "movie", "side-story", 981004)
    solo["episodes"], bonus["episodes"], bonus["optional"] = 6, 1, True
    long_run = dict(release(981007, "Voyagers"), episodes=170)
    sequel = dict(release(981008, "Voyagers Season 2", "tv", "sequel", 981007), episodes=12)
    # A missing special sits after a film. The last local release is not
    # covered by the guide and has no explicit optional flag.
    bridge = dict(release(981009, "High Tide", "movie"), episodes=1)
    missing = dict(release(981010, "Low Tide", "special", "sequel", 981009), episodes=1)
    horizon = dict(release(981011, "On the Horizon", "tv", "sequel", 981010), episodes=2)
    later = dict(release(981012, "The Crossing", "movie", "sequel", 981011), episodes=1)
    tides = group(981009, "Tides", [{"title": "Sequence", "releases": [bridge, missing, horizon, later]}],
                  [bridge, missing, horizon])
    media = root / "media"
    write_media(root, container, parts + [standalone, solo, bonus, long_run, sequel, bridge, horizon, later])
    interlude, = (media / extra["alias"] / "Season 01").glob("*.mp4")
    interlude.with_suffix(".nfo").write_text(
        "<episodedetails><title>Side story</title><season>1</season><episode>1</episode>"
        "<tag>restricted</tag></episodedetails>")
    for part, count in [(show, 12), (standalone, 7), (long_run, long_run["episodes"]), (horizon, 2)]:
        video, = (media / part["alias"] / "Season 01").glob("*.mp4")
        for n in range(2, count + 1):
            file = video.with_name(video.name.replace("E01", f"E{n:02}"))
            os.link(video, file)
            if n == 5:
                file.with_suffix(".nfo").write_text(
                    "<episodedetails><title>The Lighthouse</title><season>1</season><episode>5</episode></episodedetails>")
            if part is standalone and n == 2:
                file.with_suffix(".nfo").write_text(
                    "<episodedetails><title>Secluded scene</title><season>1</season><episode>2</episode>"
                    "<tag>restricted</tag></episodedetails>")
    guide = group(981001, show["title"], [{"title": "Main", "releases": parts}], [show, combined, film])
    guide["curatedReleaseOrder"] = True
    with_bonus = group(981004, solo["title"], [{"title": "Main", "releases": [solo, bonus]}], [solo])
    long_series = group(981007, long_run["title"], [{"title": "Main", "releases": [long_run, sequel]}],
                        [long_run, sequel])
    (media / ".ryokan-franchises.json").write_text(json.dumps({
        "schemaVersion": 1, "retirementRevision": 0, "retirements": [], "franchises": [guide, with_bonus, long_series, tides]}))
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []} for k in ("Series", "Season", "Episode")]}}, 204)
    for task in ("RefreshLibrary", PREPARE, ACTIVATE):
        app.run_task(task)
    series = {row["Name"]: row["Id"] for row in app.items("Series")}
    files = {(e["ParentIndexNumber"], e["IndexNumber"]): e["Id"]
             for e in app.items("Episode", ParentId=series["Northern Lights"])}

    def counter(item, expected=200):
        return app.call(f"/RyokanCompanion/Counter/{item}", expected=expected)

    def overview(item, expected=200, viewer=app):
        return viewer.call(f"/RyokanCompanion/Overview/{item}", expected=expected)

    tide = series["Tides"]
    queue = app.call(f"/Shows/{tide}/Episodes?userId={user}&sortBy=SortName&isMissing=false")["Items"]
    assert [row["ParentIndexNumber"] for row in queue] == [1, 2, 2, 3]
    film_id = queue[0]["Id"]
    steps = overview(tide)["guide"]["route"]
    assert counter(film_id)["afterSeason"] == steps[0]["afterSeason"] == dict(
        title="On the Horizon", missing="Low Tide · Special", optionalBefore=[]), steps
    assert counter(queue[2]["Id"])["afterSeason"] == steps[2]["afterSeason"] == dict(
        title="The Crossing · Movie", outsideGuide=True, optionalBefore=[]), steps

    # Count past a typical first page of episodes. The sequel belongs in
    # the series overview, never in the current season's remaining count.
    voyagers = series[long_run["title"]]
    first_season = {e["IndexNumber"]: e["Id"] for e in app.items("Episode", ParentId=voyagers)
                    if e["ParentIndexNumber"] == 1}
    assert len(first_season) == 170
    for n in (5, 99, 100, 169, 170):
        state = counter(first_season[n])
        assert state["total"] == 170 and state["remaining"] == state["available"] == 170 - n, state
        assert state.get("nextPlayable") == (n + 1 if n < 170 else None)
    assert overview(voyagers)["summary"]["available"] == 171

    north = series["Northern Lights"]
    seasons = {s["IndexNumber"]: s["Id"] for s in app.items("Season", ParentId=north)}
    details = overview(north)
    assert details["guide"] == app.call(f"/RyokanCompanion/Guide/{north}")
    assert details["summary"] == dict(available=14, total=16, upcoming=0, nextAiring=None, label=None, releases=2), details["summary"]
    assert overview(seasons[3]) == dict(guide=None, summary=dict(available=2, total=4, upcoming=0,
                                                               nextAiring=None, label=None, releases=1))
    for item in (files[1, 5], seasons[2], seasons[4], series["Harbor"], uuid.uuid4().hex):
        overview(item, 204)
    app.call(f"/RyokanCompanion/Overview/{north}", token="", expected=401)

    info = counter(files[1, 5])
    assert info == dict(first=5, last=5, total=12, remaining=7, nextGap=None, nextPlayable=6,
                        available=7, upcoming=0, compactSeriesName=None,
                        afterSeason=dict(title="Voyage · ONA", optionalBefore=["Interlude · Optional OVA"])), info
    # A missing target must stop the suggestion, even with a visible season.
    source, = (media / combined["alias"] / "Season 01").glob("*.mp4")
    moved = root / "held.mp4"
    source.rename(moved)
    try:
        wait_for(lambda: "afterSeason" not in counter(files[1, 5]))
        assert overview(seasons[3])["summary"]["available"] == 0
        assert overview(north)["summary"]["available"] == 12 and overview(north)["summary"]["total"] == 16
    finally:
        moved.rename(source)
    wait_for(lambda: counter(files[1, 5]).get("afterSeason"))
    assert counter(files[1, 12])["remaining"] == 0
    counter(files[2, 1], 204)
    # Episodes 3 and 4 are absent. Do not promise the film after episode 2.
    assert counter(files[3, 1]) == dict(first=1, last=2, total=4, remaining=2, nextGap=None,
                                        available=0, upcoming=0, compactSeriesName=None)
    counter(files[4, 1], 204)
    app.call(f"/RyokanCompanion/Counter/{files[1, 5]}", token="", expected=401)
    counter(series["Northern Lights"], 204)
    counter(uuid.uuid4().hex, 204)
    harbor = {e["IndexNumber"]: e["Id"] for e in app.items("Episode", ParentId=series["Harbor"])}
    counter(harbor[1], 204)

    def publish_bridge(status, age=0, alias=missing["alias"]):
        publish_availability(container, media, {
            "schemaVersion": 1, "kind": "ryokan-availability", "generatedAt": int(time.time()) - age,
            "releases": [dict(sourceProviderId=981010, alias=alias, episodes={"1": status})]})
        guide = overview(tide)["guide"]
        row, gap = guide["route"][:2]
        assert counter(film_id)["afterSeason"] == row["afterSeason"]
        assert row["afterSeason"]["title"] == "On the Horizon"
        return gap.get("availability"), row["afterSeason"]

    for status, reason in [("pending", "Download or import pending"),
                           ("validating", "Awaiting verification or import"),
                           ("held", "Import held for review"),
                           ("unmonitored", "Unmonitored")]:
        label, after = publish_bridge(status)
        assert label == reason and after["waiting"] == reason + " · Low Tide · Special", after
    label, after = publish_bridge("required")
    assert label == after["missingReason"] == "Monitored, no file yet"
    for bad in [dict(age=600), dict(alias="Unrelated")]:
        label, after = publish_bridge("pending", **bad)
        assert not label and "waiting" not in after and "missingReason" not in after

    publish_availability(container, media, {
        "schemaVersion": 1, "kind": "ryokan-availability", "generatedAt": int(time.time()),
        "releases": [dict(sourceProviderId=981010, alias=missing["alias"], episodes={"1": "upcoming"})],
        "seasons": [dict(sourceProviderId=20918, alias=combined["alias"], total=4, upcoming=[2, 3, 4],
                         nextAiring=dict(episode=3, date="2099-07-12"))]})
    airing = dict(episode=3, at=None, date="2099-07-12")
    waiting = counter(film_id)["afterSeason"]
    assert waiting == dict(title="On the Horizon", optionalBefore=[],
                           waiting="Upcoming · Low Tide · Special"), waiting
    assert overview(tide)["guide"]["route"][1]["availability"] == "Upcoming"
    assert waiting == overview(tide)["guide"]["route"][0]["afterSeason"]
    assert overview(north)["summary"] == dict(available=14, total=16, upcoming=2, label="Voyage",
                                               releases=2, nextAiring=airing)
    assert overview(seasons[3])["summary"]["nextAiring"] == airing == counter(files[3, 1])["nextAiring"]

    def publish(total=None, provider=981003, age=0, duplicate=False, **fields):
        hint = dict(sourceProviderId=provider, alias="Harbor", total=total, **fields)
        # A stale single-season claim must never override the grouped sequel.
        grouped = dict(sourceProviderId=981001, alias=show["alias"], total=12, singleMainSeason=True)
        main = dict(sourceProviderId=981004, alias=solo["alias"], total=6, singleMainSeason=True, upcoming=[5, 6])
        publish_availability(container, media, {
            "schemaVersion": 1, "kind": "ryokan-availability", "generatedAt": int(time.time()) - age,
            "releases": [dict(sourceProviderId=981003, alias="Harbor", episodes={"2": "pending"}),
                         dict(sourceProviderId=981004, alias=solo["alias"], episodes={"4": "upcoming", "5": "upcoming"})],
            "seasons": [hint, hint] if duplicate else [hint, grouped, main]})

    for bad in [dict(total=3), dict(provider=981001), dict(age=600), dict(duplicate=True),
                dict(total=12, upcoming=[13]), dict(total=12, upcoming=[8, 8])]:
        publish(**bad)
        counter(harbor[1], 204)
        overview(series["Harbor"], 204)
    publish(12)
    assert counter(harbor[1])["remaining"] == 11 and counter(harbor[1])["compactSeriesName"] is None
    assert counter(files[1, 5])["compactSeriesName"] is None
    with_movie = {e["ParentIndexNumber"]: e["Id"] for e in app.items("Episode", ParentId=series["Sea Glass"])}
    assert counter(with_movie[1]) == dict(first=1, last=1, total=6, remaining=5, nextGap=None,
                                           available=0, upcoming=3, compactSeriesName="Sea Glass")
    assert overview(series["Sea Glass"])["summary"]["upcoming"] == 3
    counter(with_movie[2], 204)
    publish(12, age=600)
    assert counter(with_movie[1])["compactSeriesName"] is None and counter(with_movie[1])["upcoming"] == 0
    assert overview(series["Sea Glass"])["summary"]["upcoming"] == 0
    publish(12)
    secret = uuid.uuid4().hex
    denied = app.call("/Users/New", "POST", {"Name": "Restricted", "Password": secret})
    app.call(f"/Users/{denied['Id']}/Policy", "POST", dict(denied["Policy"], BlockedTags=["restricted"]), 204)
    restricted = Jellyfin(base)
    restricted.token = restricted.call("/Users/AuthenticateByName", "POST",
                                       {"Username": "Restricted", "Pw": secret})["AccessToken"]
    first = f"/RyokanCompanion/Counter/{harbor[1]}"
    assert restricted.call(first)["nextGap"] is None and restricted.call(first)["available"] == 5
    assert "nextPlayable" not in restricted.call(first)
    assert overview(series["Harbor"], viewer=restricted)["summary"]["available"] == 6
    assert overview(series["Harbor"])["summary"]["available"] == 7
    restricted_order = restricted.call(f"/RyokanCompanion/Counter/{files[1, 5]}")["afterSeason"]
    assert restricted_order == dict(title="Voyage · ONA", optionalBefore=[]), restricted_order
    publish()
    assert overview(series["Harbor"])["summary"]["total"] is None
    restricted.call(first, expected=204)
    assert counter(harbor[1]) == dict(first=1, last=1, total=None, remaining=6, nextGap=None,
                                      available=6, upcoming=0, compactSeriesName=None, nextPlayable=2)
    counter(harbor[7], 204)
    publish(singleMainSeason=True)
    assert counter(harbor[7])["compactSeriesName"] == "Harbor"
    publish(upcoming=[9])
    assert counter(harbor[7])["upcoming"] == 1 and counter(harbor[7])["total"] is None
    # A missing file with no future date is not a future airing. A playable file
    # wins over its calendar row and a combined file consumes both slots.
    publish(12, singleMainSeason=True, upcoming=[7, 9, 10, 11, 12])
    assert counter(harbor[5]) == dict(first=5, last=5, total=12, remaining=7, nextGap=None,
                                      available=2, upcoming=4, compactSeriesName="Harbor", nextPlayable=6), counter(harbor[5])
    assert counter(harbor[7])["nextGap"] is None
    publish(12, upcoming=[8, 9, 10, 11, 12])
    assert counter(harbor[5])["compactSeriesName"] is None  # Sequel added.
    future = int(time.time()) + 86400
    for bad in [None, "invalid", dict(episode=8, at=future - 90000), dict(episode=8, date="2099-02-29"),
                dict(episode=8, at=future, date="2099-07-12"), dict(episode=7, at=future),
                dict(episode=10, at=future), dict(episode=8, at="soon")]:
        publish(12, upcoming=[7, 8], nextAiring=bad)
        info = counter(harbor[5])
        assert info["upcoming"] == 1 and "nextAiring" not in info, info
        assert overview(series["Harbor"])["summary"]["nextAiring"] is None
    publish(12, upcoming=[8], nextAiring=dict(episode=8, date="2099-07-12"))
    assert counter(harbor[5])["nextAiring"] == dict(episode=8, at=None, date="2099-07-12")
    assert overview(series["Harbor"])["summary"]["nextAiring"]["date"] == "2099-07-12"
    publish(12, singleMainSeason=True, upcoming=[8, 9, 10, 11, 12], nextAiring=dict(episode=8, at=future))
    assert counter(harbor[5])["nextAiring"] == dict(episode=8, at=future, date=None)
    assert counter(harbor[7])["nextGap"] == "upcoming"
    standalone_season, = app.items("Season", ParentId=series["Harbor"])
    standalone_summary = overview(series["Harbor"])["summary"]
    assert standalone_summary == overview(standalone_season["Id"])["summary"]
    assert standalone_summary == dict(available=7, total=12, upcoming=5, label=None, releases=1,
                                      nextAiring=dict(episode=8, at=future, date=None))
    app.call(f"/Users/{denied['Id']}/Policy", "POST", dict(denied["Policy"], EnableMediaPlayback=False), 204)
    overview(series["Harbor"], 204, restricted)
    disabled = overview(north, viewer=restricted)
    assert disabled["summary"] is None
    assert disabled["guide"] == restricted.call(f"/RyokanCompanion/Guide/{north}")
    assert not disabled["guide"]["afterSeason"] and not any(r["afterSeason"] for r in disabled["guide"]["route"])
    print("Verified season counts, combined episodes, unknown totals, movies and inconsistent metadata.", flush=True)

    if args.playwright:
        subprocess.run(["node", str(Path(__file__).with_name("episode_counter_browser.cjs"))], check=True, text=True,
                       input=json.dumps(dict(base=base, password=password, item=files[1, 5], partial=harbor[5],
                                             series=north, season=seasons[3], harbor=series["Harbor"], bridge=film_id,
                                             standalone=standalone_season["Id"], film=seasons[4],
                                             status=str(media / ".ryokan-availability.json"),
                                             playwright=str(args.playwright.resolve()),
                                             output=str(args.output.resolve()) if args.output else None)))


if __name__ == "__main__":
    main(run, install_current=True)
