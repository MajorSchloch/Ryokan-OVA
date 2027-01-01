"""Extend only clear catalog links, retaining missing steps and the native shelf."""
import json
import time
import uuid

from library import ACTIVATE, PREPARE, group, release
from verify import Jellyfin, main, publish_availability, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    user = app.setup("GuideViewer", uuid.uuid4().hex)
    media = root / "media"
    groups, files, expected = [], [], {}

    def catalog(title, releases, route, order=None):
        owner = route[-1]["aniListId"]
        row = group(owner, title, [{"title": "Sequence", "releases": releases}], route)
        row.update(franchiseId="ryokan:" + uuid.uuid4().hex, routeLabel="Release order",
                   metadataReleaseIds=[owner])
        groups.append(row)
        files.extend(r for r in releases if r["alias"])
        expected[title] = [r["aniListId"] for r in order or route]
        return row

    def step(key, name, relation="main", peer=None, kind="tv", added=True):
        row = dict(release(key, name, kind, relation, peer), episodes=1)
        if not added:
            row.update(sourceProviderId=None, alias=None)
        return row

    first = step(910001, "Departure", "prequel", 910002)
    missing = step(910002, "Night Crossing", "sequel", 910001, "movie", False)
    second = step(910003, "Arrival", "sequel", 910002)
    recap = step(910004, "The Journey", "recap", 910001, "movie", False)
    catalog("Voyage", [first, missing, second, recap], [missing, second], [first, missing, second])
    start = step(910005, "Bay")
    midway = dict(step(910006, "Breakwater", "sequel", 910005), episodes=3)
    finish = step(910007, "Inland", "sequel", 910006)
    catalog("Coastal", [start, midway, finish], [start], [start, midway, finish])
    files.remove(midway)

    for i, case in enumerate(("Bridge", "Two editions", "Optional neighbour", "Competing predecessor")):
        key = 911000 + 10 * i
        start = step(key, case + " Opening", "prequel", key + 1)
        film = step(key + 1, case + " Film", "alternate", key + 2, "movie")
        edition = step(key + 2, case + " Edit", "alternate", key + 1, added=case == "Two editions")
        end = step(key + 3, case + " End", "sequel", key + 1)
        parts = [start, film, edition, end]
        if case == "Optional neighbour":
            end["optional"] = True
        if case == "Competing predecessor":
            parts.append(step(key + 4, "Another start", "prequel", key + 3, added=False))
        guide = catalog(case, parts, [start], [start, film, end] if case == "Bridge" else None)
        guide["optionalBranches"] = [{"title": "Editions", "releases": [film, edition]}]

    for i, case in enumerate(("Curated", "Reversed", "Fork", "Cycle", "Spin off")):
        key = 912000 + 10 * i
        a = step(key, case + " Start")
        b = step(key + 1, case + " End", "spin-off" if case == "Spin off" else "sequel", key)
        parts = [b, a] if case == "Reversed" else [a, b]
        if case == "Fork":
            parts.append(step(key + 2, "Other ending", "sequel", key, added=False))
        if case == "Cycle":
            a.update(relation="sequel", relatedTo=key + 2)
            parts.extend([step(key + 2, "Beginning again", "sequel", key + 1),
                          step(key + 3, "Exit", "sequel", key + 1, added=False)])
        catalog(case, parts, [a])["curatedReleaseOrder"] = case == "Curated"

    # A local season beyond the curated list is insufficient on its own.
    for i, case in enumerate(("Unseen fork", "Branch", "Side tale", "Loop", "Two leads", "Second edition",
                              "Hidden loop", "Out of order", "Optional sequel")):
        key = 913000 + 10 * i
        start = step(key, case + " Start")
        end = step(key + 1, case + " End", "side-story" if case == "Side tale" else "sequel", key)
        parts = [start, end]
        if case == "Unseen fork":
            parts.append(step(key + 2, "Untracked sequel", "sequel", key, added=False))
        if case == "Two leads":
            parts.append(step(key + 2, "Earlier", "prequel", key + 1, added=False))
        if case == "Second edition":
            parts.append(step(key + 2, "Different cut", "alternate", key + 1, added=False))
        if case == "Loop":
            start.update(relation="sequel", relatedTo=key + 1)
        if case == "Hidden loop":
            start.update(relation="sequel", relatedTo=key + 2)
            parts.append(step(key + 2, "Unseen return", "sequel", key + 1, added=False))
        if case == "Out of order":
            parts.reverse()
        if case == "Optional sequel":
            end["optional"] = True
        row = catalog(case, parts, [start])
        row.update(curatedReleaseOrder=True, routeLabel="First watch")
        if case == "Branch":
            row["optionalBranches"] = [{"title": "Also available", "releases": [end]}]

    chain = [step(914000, "Solstice"), step(914001, "Sunset", "sequel", 914000),
             step(914002, "Nightfall", "sequel", 914001)]
    catalog("Long day", chain, chain[:1], chain).update(curatedReleaseOrder=True, routeLabel="First watch")
    write_media(root, container, files)
    for folder, title in (("Bridge Film", "Film"), ("Nightfall", "Nightfall")):
        video, = (media / folder / "Season 01").glob("*.mp4")
        video.with_suffix(".nfo").write_text(
            f"<episodedetails><title>{title}</title><season>1</season><episode>1</episode>"
            "<tag>restricted</tag></episodedetails>")
    (media / ".ryokan-franchises.json").write_text(json.dumps({
        "schemaVersion": 1, "retirementRevision": 0, "retirements": [], "franchises": groups}))
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    for task in ("RefreshLibrary", PREPARE, ACTIVATE):
        app.run_task(task)
    series = {row["Name"]: row["Id"] for row in app.items("Series")}
    assert set(series) == set(expected), list(series)
    publish_availability(container, media, {
        "kind": "ryokan-availability", "schemaVersion": 1, "generatedAt": int(time.time()),
        "releases": [dict(sourceProviderId=910006, alias=midway["alias"],
                          episodes={"1": "unmonitored", "2": "validating", "3": "required"})]})

    def view(title, client=app):
        return client.call("/RyokanCompanion/Guide/" + series[title])

    for name, ids in expected.items():
        order = view(name)["route"]
        assert [r["releaseId"] for r in order] == ids, (name, order)
    opening, middle, _ = view("Coastal")["route"]
    assert middle["availability"] == "Episode 2 · Awaiting verification or import"
    assert opening["afterSeason"]["waiting"] == middle["availability"] + " · Breakwater"
    page = view("Voyage")
    queue = app.call(f"/Shows/{series['Voyage']}/Episodes?userId={user}&sortBy=SortName&isMissing=false")["Items"]
    assert [r["ParentIndexNumber"] for r in queue] == [1, 2]
    assert page["playback"]["next"]["itemId"].replace("-", "") == queue[0]["Id"]
    assert page["route"][1]["availability"] == "Not added to Ryokan"
    after = app.call("/RyokanCompanion/Counter/" + queue[0]["Id"])["afterSeason"]
    assert after == page["route"][0]["afterSeason"] == dict(
        title="Arrival", optionalBefore=[], missing="Night Crossing · Movie", missingReason="Not added to Ryokan")
    app.call(f"/UserPlayedItems/{queue[0]['Id']}?userId={user}", "POST")
    assert view("Voyage")["playback"]["next"]["hold"] == "Not added to Ryokan."
    assert [r["releaseId"] for r in view("Bridge")["optionalBranches"][0]["releases"]] == [911002]

    secret = uuid.uuid4().hex
    denied = app.call("/Users/New", "POST", {"Name": "Restricted", "Password": secret})
    app.call(f"/Users/{denied['Id']}/Policy", "POST", dict(denied["Policy"], BlockedTags=["restricted"]), 204)
    viewer = Jellyfin(base)
    viewer.token = viewer.call("/Users/AuthenticateByName", "POST",
                               {"Username": "Restricted", "Pw": secret})["AccessToken"]
    assert [r["releaseId"] for r in view("Long day", viewer)["route"]] == [914000]
    hidden = view("Bridge", viewer)
    assert [r["releaseId"] for r in hidden["route"]] == [911000], hidden
    assert not hidden["optionalBranches"][0]["releases"][0].get("availability")
    print("Verified both guide directions, explicit editions, competing links, missing releases and hidden files.")


if __name__ == "__main__":
    main(run, install_current=True)
