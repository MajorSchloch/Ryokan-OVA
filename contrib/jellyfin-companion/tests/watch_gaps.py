"""Exercise incomplete routes, episode recovery and native queues with disposable histories."""
import json
import os
from pathlib import Path
import subprocess
import time
import uuid

from library import ACTIVATE, PREPARE, group, release
from verify import GUID, Jellyfin, main, publish_availability, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    admin = app.setup("FixtureAdmin", uuid.uuid4().hex)
    password = uuid.uuid4().hex
    user = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": password})["Id"]
    viewer = Jellyfin(base)
    viewer.token = viewer.call("/Users/AuthenticateByName", "POST", {"Username": "Viewer", "Pw": password})["AccessToken"]

    prologue = release(610001, "Prologue", "movie", "prequel", 610002)
    first = release(610002, "Northern Lights")
    bridge = release(610003, "Crossing the Sound", "movie", "sequel", 610002)
    second = release(610004, "Southern Lights", "tv", "sequel", 610003)
    recap = release(610005, "Afterglow", "movie", "recap", 610004)
    extra = release(610006, "Night Sky", "special", "sequel", 610004)
    for part in (prologue, bridge, recap, extra):
        part.update(alias=None, sourceProviderId=None, episodes=1)
    first["episodes"] = second["episodes"] = 2
    route = [prologue, first, bridge, second, recap, extra]

    def guide(name, owner, parts):
        return group(owner["aniListId"], name, [{"title": "Sequence", "releases": parts}], parts)

    incomplete = release(620001, "Coral Coast")
    incomplete["episodes"] = 3
    finale = release(620002, "At Sea", "tv", "sequel", 620001)
    finale["episodes"] = 1
    lengths = [1, 3, 2]
    aligned = [release(630001 + i, f"River Journey {i + 1}") for i in range(len(lengths))]
    for part, count in zip(aligned, lengths):
        part["episodes"] = count
    story = release(640001, "Arrival")
    sequel = release(640002, "Departure", "tv", "sequel", 640001)
    story["episodes"], sequel["episodes"] = 7, 1
    # The first-watch list ended before a new, directly linked special aired.
    # An untracked recap in the catalog is not part of that list.
    opening = dict(release(650001, "Equinox"), episodes=3)
    middle = dict(release(650002, "Meridian", "ona", "side-story", 650001), episodes=1)
    summary = dict(release(650003, "Look Back", "movie", "recap", 650002),
                   alias=None, sourceProviderId=None, optional=True, episodes=1)
    continuation = dict(release(650004, "Sunrise", "special", "sequel", 650002), episodes=2)
    future = dict(release(650005, "Midday", "tv", "sequel", 650004), alias=None, sourceProviderId=None)
    parts = [opening, middle, summary, continuation, future]
    dawn = group(650001, "Dawn", [{"title": "Sequence", "releases": parts}], parts[:2])
    dawn.update(franchiseId="ryokan:" + uuid.uuid4().hex, routeLabel="First watch", curatedReleaseOrder=True,
                metadataReleaseIds=[650001], optionalBranches=[{"title": "Recaps", "releases": [summary]}])
    guides = [guide("Lights", first, route), guide("Coast", incomplete, [incomplete, finale]),
              guide("River", aligned[0], aligned), guide("Islands", story, [story, sequel]), dawn]
    media = root / "media"
    available = [first, second, incomplete, finale, *aligned, story, sequel, opening, middle, continuation]
    write_media(root, container, available)
    for part in available:
        video, = (media / part["alias"]).glob("Season 01/*.mp4")
        for number in range(2, part["episodes"] + 1):
            if (part in (incomplete, opening, continuation) and number == 2) or (part is story and number in (2, 4, 6)):
                continue
            os.link(video, video.with_name(video.name.replace("E01", f"E{number:02}")))
    third, = (media / story["alias"]).glob("Season 01/*E03.mp4")
    third.with_suffix(".nfo").write_text(
        "<episodedetails><title>Secluded scene</title><season>1</season><episode>3</episode>"
        "<tag>restricted</tag></episodedetails>")
    (media / ".ryokan-franchises.json").write_text(json.dumps({
        "schemaVersion": 1, "franchises": guides, "retirementRevision": 0, "retirements": []}))
    config = f"/Plugins/{GUID}/Configuration"
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=False), 204)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []} for k in ("Series", "Season", "Episode")]}}, 204)
    app.run_task("RefreshLibrary")
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    shows = {s["Name"]: s["Id"] for s in app.items("Series")}
    assert set(shows) == {"Lights", "Coast", "River", "Islands", "Dawn"}, list(shows)

    def episodes(sid):
        return {(e["ParentIndexNumber"], e["IndexNumber"]): e["Id"] for e in app.items("Episode", ParentId=sid)}

    def watch(sid, client=viewer):
        return client.call(f"/RyokanCompanion/Guide/{sid}")

    def counter(item, client=viewer, expected=200):
        return client.call(f"/RyokanCompanion/Counter/{item}", expected=expected)

    def played(item):
        viewer.call(f"/UserPlayedItems/{item}?userId={user}", "POST")

    def check_next(sid, expected):
        for query in ("", f"&seriesId={sid}"):
            rows = viewer.call(f"/Shows/NextUp?userId={user}&limit=100" + query)["Items"]
            assert [r["Id"] for r in rows if r.get("SeriesId") == sid] == ([expected] if expected else [])
        step = watch(sid)["playback"]["next"]
        assert (step["itemId"].replace("-", "") if step and step["itemId"] else None) == expected, step

    def queue(sid, query="sortBy=SortName&isMissing=false"):
        result = viewer.call(f"/Shows/{sid}/Episodes?userId={user}&limit=150&" + query)
        return [r["Id"] for r in result["Items"]]

    sid = shows["Lights"]
    files = episodes(sid)
    assert queue(sid) == [files[k] for k in sorted(files)]
    # Stock Play All continues past the missing film. Watch next holds.
    jump = counter(files[1, 2])["afterSeason"]
    assert jump == dict(title="Southern Lights", optionalBefore=[], missing="Crossing the Sound · Movie"), jump
    assert watch(sid)["route"][1]["afterSeason"] == jump
    assert queue(sid, f"startItemId={files[1, 2]}&isMissing=false")[1] == files[2, 1]

    def gap(client, missing, text, choice):
        page = watch(sid, client)
        step = page["playback"]["next"]
        assert not step["itemId"] and step["title"] == missing["title"] and text in step["hold"], step
        assert page["optionalBeforeNext"] == [] and "queue" not in page["playback"]
        assert not any(r["optional"] for r in page["route"])
        later = page["availableStart"]
        assert (later["itemId"].replace("-", "") if later else None) == choice
        client.call(f"/RyokanCompanion/Guide/{sid}/Play", "POST", expected=409)

    gap(viewer, prologue, "prequel movie", files[1, 1])
    gap(app, prologue, "prequel movie", files[1, 1])
    progress = f"/UserItems/{files[2, 1]}/UserData?userId={admin}"
    app.call(progress, "POST", {"PlaybackPositionTicks": 370000000, "IsFavorite": True})
    saved = app.call(progress)
    played(files[1, 1])
    check_next(sid, files[1, 2])
    assert watch(sid)["afterSeason"] == jump
    played(files[1, 2])
    gap(viewer, bridge, "movie", files[2, 1])
    if args.playwright:
        subprocess.run(["node", str(Path(__file__).with_name("optional_browser.cjs"))], check=True, text=True,
                       input=json.dumps(dict(base=base, series=sid, password=password, gap=files[2, 1],
                                             output=str(args.output.resolve()) if args.output else None,
                                             playwright=str(args.playwright.resolve()))))
    played(files[2, 1])
    check_next(sid, files[2, 2])
    played(files[2, 2])
    gap(viewer, recap, "recap", None)
    hold = watch(sid)["playback"]["next"]["hold"]
    assert "One more release" in hold and "watched everything available" in hold
    resume = watch(sid, app)
    step = resume["playback"]["next"]
    assert step["itemId"].replace("-", "") == files[2, 1] and step["positionTicks"] == 370000000
    assert resume["availableStart"] is None and app.call(progress) == saved
    assert not app.call(f"/UserItems/{files[1, 1]}/UserData?userId={admin}")["Played"]

    sid = shows["Coast"]
    files = episodes(sid)
    played(files[1, 1])
    played(files[1, 3])
    page = watch(sid)
    step = page["playback"]["next"]
    assert step["episode"] == 2 and not step["itemId"] and not page["availableStart"]
    viewer.call(f"/RyokanCompanion/Guide/{sid}/Play", "POST", expected=409)

    sid = shows["River"]
    files = episodes(sid)
    ordered = [files[s, e] for s, length in enumerate(lengths, 1) for e in range(1, length + 1)]
    assert queue(sid) == ordered
    boundaries = {files[s, n] for s, n in enumerate(lengths, 1)}
    for i, item in enumerate(ordered):
        played(item)
        if item in boundaries:
            check_next(sid, ordered[i + 1] if i + 1 < len(ordered) else None)
            assert queue(sid, f"startItemId={item}&isMissing=false") == ordered[i:]
    assert queue(sid) == ordered and files == episodes(sid)
    print("Verified viewer-specific release gaps, episode holds and native boundaries.", lengths, flush=True)

    sid = shows["Dawn"]
    files = episodes(sid)
    assert set(files) == {(1, 1), (1, 3), (2, 1), (3, 1)}
    ordered = [files[k] for k in sorted(files)]

    def recap_status(state):
        publish_availability(container, media, {
            "kind": "ryokan-availability", "schemaVersion": 1, "generatedAt": int(time.time()),
            "releases": [dict(sourceProviderId=650001, alias=opening["alias"],
                              episodes={"1": "required", "2": state, "3": "required"})]})

    recap_status("validating")
    wait_for(lambda: queue(sid) == ordered[:1], 10)
    played(ordered[0])
    check_next(sid, None)
    recap_status("unmonitored")
    wait_for(lambda: queue(sid) == ordered, 10)
    check_next(sid, ordered[1])
    page = watch(sid)
    assert page["routeLabel"] == "Watch sequence"
    assert [step["releaseId"] for step in page["route"]] == [650001, 650002, 650004]
    assert [r["releaseId"] for r in page["optionalBranches"][0]["releases"]] == [650003]
    after = counter(ordered[2])["afterSeason"]
    assert after == page["route"][1]["afterSeason"] == dict(title="Sunrise · Special", optionalBefore=[]), after
    for i in range(1, len(ordered)):
        played(ordered[i])
        check_next(sid, ordered[i + 1] if i + 1 < len(ordered) else None)
    assert watch(sid)["playback"]["next"]["episode"] == 2
    assert queue(sid) == ordered and files == episodes(sid)

    # An ordinary series in physical order. E2 is wanted, E4 and E6 are
    # deliberately unmonitored recaps. The pending E1 upgrade has a playable copy.
    sid = shows["Islands"]
    files = episodes(sid)
    assert set(files) == {(1, 1), (1, 3), (1, 5), (1, 7), (2, 1)}
    original = [files[k] for k in sorted(files)]
    one, three = original[:2]
    status = media / ".ryokan-availability.json"

    def publish(state, *, age=0, **changes):
        slots = {"1": "pending", "2": state, "3": "required", "4": "unmonitored",
                 "5": "required", "6": "unmonitored", "7": "required"}
        entry = dict(sourceProviderId=story["sourceProviderId"], alias=story["alias"], episodes=slots)
        entry.update(changes)
        publish_availability(container, media, {"kind": "ryokan-availability", "schemaVersion": 1,
                             "generatedAt": int(time.time()) - age, "releases": [entry]})

    assert queue(sid) == original
    # A restricted viewer cannot see the status of an upgrade for a hidden file.
    secret = uuid.uuid4().hex
    denied = app.call("/Users/New", "POST", {"Name": "Restricted", "Password": secret})
    policy = dict(denied["Policy"], BlockedTags=["restricted"])
    app.call(f"/Users/{denied['Id']}/Policy", "POST", policy, 204)
    restricted = Jellyfin(base)
    restricted.token = restricted.call("/Users/AuthenticateByName", "POST",
                                       {"Username": "Restricted", "Pw": secret})["AccessToken"]
    publish("unmonitored", episodes={"1": "required", "2": "unmonitored", "3": "validating",
                                    "4": "unmonitored", "5": "required", "6": "unmonitored", "7": "required"})
    gaps = watch(sid, restricted)["route"][0]["gaps"]
    assert len(gaps) == 1 and gaps[0]["episode"] == 3 and "unavailable" in gaps[0]["hold"], gaps
    assert not watch(sid)["route"][0]["gaps"]
    assert counter(three, restricted, 204) is None
    assert not counter(one, restricted)["nextGap"]
    assert not counter(one)["nextGap"]
    assert [r["Id"] for r in restricted.call(f"/Shows/{sid}/Episodes?startItemId={one}")["Items"]] == [one]
    publish("pending")
    wait_for(lambda: queue(sid) == [one], 10)
    # A new viewer may start at S01E01 without reading the whole series.
    # An unindexed source outage must still stop that first suggestion.
    def first_suggestion():
        rows = viewer.call(f"/Shows/NextUp?seriesId={sid}&userId={user}")["Items"]
        return [r["Id"] for r in rows]

    assert first_suggestion() == [one]
    first_source, = (media / story["alias"]).glob("Season 01/*E01.mp4")
    offline = first_source.with_suffix(".offline")
    first_source.rename(offline)
    try:
        wait_for(lambda: first_suggestion() == [], 10)
    finally:
        offline.rename(first_source)
    wait_for(lambda: first_suggestion() == [one], 10)
    info = counter(one)
    assert info == {"first": 1, "last": 1, "total": 7, "remaining": 6, "nextGap": "pending",
                    "available": 3, "upcoming": 0, "compactSeriesName": None,
                    "afterSeason": {"title": "Departure", "optionalBefore": []}}, info
    assert counter(one, restricted)["available"] == 2
    publish("upcoming")
    assert counter(one)["upcoming"] == 1
    publish("upcoming", age=600)
    assert counter(one)["upcoming"] == 0
    publish("pending")
    assert not counter(three)["nextGap"]
    assert watch(sid)["playback"]["next"]["itemId"].replace("-", "") == one
    assert queue(sid, f"startItemId={one}&isMissing=false") == [one]
    assert queue(sid, f"adjacentTo={one}") == [one]
    assert queue(sid, "season=1") == original[:-1]
    assert queue(sid, "season=1&sortBy=SortName&isMissing=false") == [one]
    assert queue(sid, "season=2&sortBy=SortName&isMissing=false") == original[-1:]
    assert queue(sid, f"startItemId={three}&isMissing=false") == original[1:]
    played(one)
    watched = f"/UserItems/{one}/UserData?userId={user}"
    assert counter(one)["remaining"] == 6  # Same season position on replay.
    progress = f"/UserItems/{three}/UserData?userId={admin}"
    app.call(progress, "POST", {"PlaybackPositionTicks": 370000000, "IsFavorite": True})
    before = viewer.call(watched), app.call(progress)
    assert before[0]["Played"] and before[1]["IsFavorite"]
    assert watch(sid, app)["playback"]["next"]["positionTicks"] == 370000000

    # Stock Next Up can cross an unmonitored slot, but the next
    # availability publication can turn that very same gap into a hold.
    publish("unmonitored")
    wait_for(lambda: queue(sid) == original, 10)
    check_next(sid, three)
    publish("pending")
    wait_for(lambda: queue(sid) == [one], 10)
    check_next(sid, None)
    assert before == (viewer.call(watched), app.call(progress))

    # A saved position can resume across an earlier gap, never into
    # a dangling link. No Jellyfin scan, playback edits or fake episodes.
    moved = third.with_suffix(".offline")
    third.rename(moved)
    try:
        publish("held")
        wait_for(lambda: "review" in watch(sid)["playback"]["next"]["hold"].lower(), 10)
        assert not queue(sid, f"startItemId={three}&isMissing=false")
        assert watch(sid, app)["playback"]["next"]["itemId"].replace("-", "") == one
        assert all(r["Id"] != three for r in app.call(f"/Shows/NextUp?userId={admin}&seriesId={sid}")["Items"])
        slots = watch(sid)["route"][0]["gaps"]
        assert [s["episode"] for s in slots] == [2, 3], slots
        publish("required")
        wait_for(lambda: watch(sid)["route"][0]["gaps"][0].get("throughEpisode") == 3, 10)
    finally:
        moved.rename(third)
    publish("pending")
    wait_for(lambda: watch(sid, app)["playback"]["next"]["positionTicks"] == 370000000, 10)

    # In a stock series a viewer who already started a later episode can
    # resume it across a gap, unless the client explicitly excludes resumes.
    resumed = app.call("/Users/New", "POST", {"Name": "Returning", "Password": uuid.uuid4().hex})["Id"]
    app.call(f"/UserPlayedItems/{one}?userId={resumed}", "POST")
    app.call(f"/UserItems/{three}/UserData?userId={resumed}", "POST", {"PlaybackPositionTicks": 370000000})
    upcoming = f"/Shows/NextUp?seriesId={sid}&userId={resumed}"
    assert [r["Id"] for r in app.call(upcoming)["Items"]] == [three]
    assert not app.call(upcoming + "&enableResumable=false")["Items"]

    def held(*terms):
        step = watch(sid)["playback"]["next"]
        return (step and not step["itemId"] and step["episode"] == 2 and step["title"] == story["title"]
                and any(term in step["hold"].lower() for term in terms))

    wait_for(lambda: held("pending", "download"), 10)
    check_next(sid, None)
    viewer.call(f"/RyokanCompanion/Guide/{sid}/Play", "POST", expected=409)
    if args.playwright:
        subprocess.run(["node", str(Path(__file__).with_name("optional_browser.cjs"))], check=True, text=True,
                       input=json.dumps(dict(base=base, series=sid, password=password, episodeGap=True,
                                             playwright=str(args.playwright.resolve()))))

    # Expired progress labels disappear without allowing a skip.
    publish("pending", age=3600)
    wait_for(lambda: not held("pending", "download"), 10)
    assert counter(one)["nextGap"] == "unavailable"
    assert queue(sid) == [one]
    check_next(sid, None)
    # Changing either identity field must invalidate the previous decision.
    for bad in ({"alias": "Different"}, {"sourceProviderId": 640002}):
        publish("pending", **bad)
        wait_for(lambda: queue(sid) == original, 10)
        assert not held("pending", "download")
        publish("pending")
        wait_for(lambda: queue(sid) == [one], 10)
    publish("validating")
    wait_for(lambda: held("validat", "verif"), 10)
    check_next(sid, None)
    assert queue(sid) == [one]
    publish("required")
    wait_for(lambda: not held("validat", "verif"), 10)
    check_next(sid, None)
    assert queue(sid) == [one]

    # Establish the automatic worker's source watcher before the import.
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=True), 204)
    app.run_task("RefreshLibrary")

    def order_audit():
        health = app.call("/RyokanCompanion/Health")
        audit = health.get("playbackOrder")
        return audit if health["status"] == "Checked" and audit and not audit["waiting"] else None

    audit = wait_for(order_audit)
    assert audit["verified"] == len(guides) and audit["conflicts"] == 0, audit
    # E2 now arrives without another manual scan or change to the guide.
    source, = (media / story["alias"]).glob("Season 01/*E01.mp4")
    video = source.with_name(source.name.replace("E01", "E02"))
    os.link(source, video)
    app.call("/Library/Media/Updated", "POST", {"Updates": [
        {"Path": "/" + video.relative_to(root).as_posix(), "UpdateType": "Created"}]}, 204)
    two = wait_for(lambda: episodes(sid).get((1, 2)), 120)
    wait_for(lambda: queue(sid) == [one, two, *original[1:]], 30)
    assert files.items() <= episodes(sid).items()
    check_next(sid, two)
    assert queue(sid, f"adjacentTo={two}") == [one, two, three]
    assert before == (viewer.call(watched), app.call(progress))
    for current, following in zip([two, *original[1:-1]], original[1:]):
        played(current)
        check_next(sid, following)
    assert app.call(progress) == before[1]
    print("Verified pending and validating gaps, automatic catch-up and unmonitored recaps.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
