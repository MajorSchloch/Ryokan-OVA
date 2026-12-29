"""Verify late numbered sequels in Jellyfin's native shelf, playback and Next Up."""
import json
import os
import uuid
from urllib.parse import urlencode

from library import ACTIVATE, PREPARE, group, release
from verify import GUID, Jellyfin, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    admin = app.setup("BetweenSeasons", uuid.uuid4().hex)
    credentials = {"Name": "Resuming", "Password": uuid.uuid4().hex}
    user = app.call("/Users/New", "POST", credentials)["Id"]
    viewer = Jellyfin(base, "Jellyfin Android TV", "second-viewer")
    viewer.token = viewer.call("/Users/AuthenticateByName", "POST",
                               {"Username": credentials["Name"], "Pw": credentials["Password"]})["AccessToken"]

    # No curated order. The first release points forward and each sequel
    # points back. Seasons 2 and 3 arrive after season 4 was already indexed.
    parts = [release(993101, "North", "tv", "prequel", 993102),
             release(993102, "North Season 2", "tv", "sequel", 993101),
             release(993103, "North Season 3", "tv", "sequel", 993102),
             dict(release(993104, "North Season 4", "tv", "sequel", 993103), alias="North Season 4 (2026)")]
    media = root / "media"
    write_media(root, container, parts)
    for part in parts:
        part["episodes"] = 2
        video, = (media / part["alias"]).glob("Season 01/*.mp4")
        os.link(video, video.with_name(video.name.replace("E01", "E02")))
    late = [media / part["alias"] for part in parts[1:3]]
    for folder in late:
        folder.rename(root / folder.name)
    # Announcing a future season must not undo the order of the four on disk.
    route = parts + [release(993105, "North Season 5", "tv", "sequel", 993104)]
    guide = group(993101, "North", [{"title": "Seasons", "releases": route}], route)
    guide["franchiseId"] = "ryokan:" + uuid.uuid4().hex

    def publish():
        temp = media / ".catalog.tmp"
        temp.write_text(json.dumps({"schemaVersion": 1, "retirementRevision": 0, "retirements": [],
                                    "franchises": [guide]}))
        temp.replace(media / ".ryokan-franchises.json")

    publish()
    config = f"/Plugins/{GUID}/Configuration"
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=False), 204)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    for task in ("RefreshLibrary", PREPARE, ACTIVATE):
        app.run_task(task)
    series, = app.items("Series")
    sid = series["Id"]

    def shelf(extra=""):
        rows = viewer.call(f"/Shows/{sid}/Seasons?userId={user}&fields=ProviderIds" + extra)["Items"]
        return [(int(row["ProviderIds"]["AniList"]), row["IndexNumber"], row["Id"]) for row in rows]

    def episodes():
        return {(e["ParentIndexNumber"], e["IndexNumber"]): e["Id"] for e in app.items("Episode", ParentId=sid)}

    def queue(**options):
        result = viewer.call(f"/Shows/{sid}/Episodes?" + urlencode(dict(userId=user, **options)))
        return [e["Id"] for e in result["Items"]]

    def next_up(client, uid, expected):
        path = f"/Shows/NextUp?userId={uid}"
        for url in (path, path + f"&seriesId={sid}"):
            ids = [e["Id"] for e in client.call(url)["Items"] if e.get("SeriesId") == sid]
            assert ids == ([expected] if expected else []), (url, ids, expected)

    initial, original = shelf(), episodes()
    assert [(provider, slot) for provider, slot, _ in initial] == [(993101, 1), (993104, 2)]
    assert set(original) == {(1, 1), (1, 2), (2, 1), (2, 2)}
    app.call(f"/UserPlayedItems/{original[1, 1]}?userId={admin}", "POST")
    app.call(f"/UserItems/{original[1, 2]}/UserData?userId={admin}", "POST", {"PlaybackPositionTicks": 230000000})
    for episode in (1, 2):
        viewer.call(f"/UserPlayedItems/{original[1, episode]}?userId={user}", "POST")
    viewer.call(f"/UserItems/{original[2, 1]}/UserData?userId={user}", "POST",
                {"PlaybackPositionTicks": 370000000, "IsFavorite": True})

    def snapshot():
        return {(uid, slot): client.call(f"/UserItems/{item}/UserData?userId={uid}")
                for client, uid in ((app, admin), (viewer, user)) for slot, item in original.items()}

    saved = snapshot()
    assert saved[admin, (1, 1)]["Played"] and saved[admin, (1, 2)]["PlaybackPositionTicks"] == 230000000
    assert saved[user, (1, 2)]["Played"]
    assert saved[user, (2, 1)]["PlaybackPositionTicks"] == 370000000 and saved[user, (2, 1)]["IsFavorite"]
    for folder in late:
        (root / folder.name).rename(folder)
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=True), 204)
    app.run_task("RefreshLibrary")
    wait_for(lambda: len(episodes()) == 8 and len(app.items("Series")) == 1, 120)
    files = episodes()
    assert original.items() <= files.items()
    ordered = shelf()
    assert [row[0] for row in ordered] == [part["aniListId"] for part in parts], ordered
    assert [row[1] for row in ordered] == [1, 3, 4, 2]

    def verified():
        health = app.call("/RyokanCompanion/Health")
        audit = health.get("playbackOrder")
        return health["status"] == "Checked" and audit and audit["verified"] == 1 and not health["issues"]

    wait_for(verified, 60)
    assert [ordered[0], ordered[-1]] == initial
    assert shelf("&sortBy=IndexNumber") == sorted(ordered, key=lambda row: row[1])
    physical = [files[key] for key in sorted(files)]
    sequence = [files[slot, episode] for slot in (1, 3, 4, 2) for episode in (1, 2)]
    assert queue() == queue(isMissing="false") == physical
    assert queue(isMissing="false", sortBy="SortName") == sequence
    for boundary in (1, 3, 5):
        assert queue(startItemId=sequence[boundary], isMissing="false") == sequence[boundary:]
        assert queue(adjacentTo=sequence[boundary], limit=3) == sequence[boundary - 1:boundary + 2]
    next_up(app, admin, sequence[1])
    next_up(viewer, user, sequence[6])
    assert snapshot() == saved

    # Finishing season 1 advances only this viewer to season 2. The other
    # viewer's explicit start in season 4 must continue to win.
    app.call(f"/UserPlayedItems/{sequence[1]}?userId={admin}", "POST")
    next_up(app, admin, sequence[2])
    next_up(viewer, user, sequence[6])
    saved = snapshot()

    # Losing the first file of season 2 stops autoplay at the boundary.
    # The existing season 4 resume remains available to the other viewer.
    source, = late[0].glob("Season 01/*E01.mp4")
    held = root / "held.mp4"
    source.rename(held)
    try:
        wait_for(lambda: queue(isMissing="false", sortBy="SortName") == sequence[:2], 10)
        assert queue(startItemId=sequence[1], isMissing="false") == [sequence[1]]
        assert queue(adjacentTo=sequence[1], limit=3) == sequence[:2]
        next_up(app, admin, None)
        next_up(viewer, user, sequence[6])
    finally:
        held.rename(source)
    wait_for(lambda: queue(isMissing="false", sortBy="SortName") == sequence, 10)
    next_up(app, admin, sequence[2])
    assert snapshot() == saved

    # Two sequels now claim the same predecessor. Numbers and dates alone
    # cannot authorize a change to native playback order.
    parts[2]["relatedTo"] = parts[0]["aniListId"]
    publish()
    app.run_task("RefreshLibrary")
    wait_for(lambda: shelf() == sorted(ordered, key=lambda row: row[1]), 90)
    assert queue(isMissing="false", sortBy="SortName") == physical
    next_up(app, admin, physical[2])
    assert episodes() == files and snapshot() == saved
    print("Verified late sequels, native playback, conflicting links and both viewers' progress.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
