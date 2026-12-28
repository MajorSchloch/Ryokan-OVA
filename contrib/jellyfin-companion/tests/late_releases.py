"""Check late releases against real per-viewer Continue Watching, Next Up and guide responses."""
import json
import uuid

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, Jellyfin, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    app.setup("Admin", uuid.uuid4().hex)
    users = {}
    for name in ("Finished", "Resuming", "Between", "Fresh"):
        password = uuid.uuid4().hex
        user = app.call("/Users/New", "POST", {"Name": name, "Password": password})["Id"]
        viewer = Jellyfin(base, "Jellyfin Web")
        viewer.token = viewer.call("/Users/AuthenticateByName", "POST",
                                   {"Username": name, "Pw": password})["AccessToken"]
        users[name] = (user, viewer)

    first = release(570001, "First arc")
    second = release(570002, "Second arc", "tv", "sequel", first["aniListId"])
    bonus = release(570003, "Side story", "movie", "side-story", first["aniListId"])
    bonus["optional"] = True
    prequel = release(570004, "Earlier arc", "movie", "prequel", first["aniListId"])
    sequel = release(570005, "Next arc", "tv", "sequel", second["aniListId"])
    parts = [first, second, bonus, prequel, sequel]
    for part in parts:
        part["episodes"] = 1
    media = root / "media"
    write_media(root, container, parts)
    for part in (bonus, prequel, sequel):
        (media / part["alias"]).rename(root / part["alias"])

    route, extras = [first, second], []

    def publish():
        guide = group(first["aniListId"], "Arc fixture", [{"title": "Arcs", "releases": route + extras}], route)
        guide["curatedReleaseOrder"] = True
        if extras:
            guide["optionalBranches"] = [{"title": "Optional film", "releases": extras}]
        temporary = media / ".catalog.tmp"
        temporary.write_text(json.dumps({"schemaVersion": 1, "franchises": [guide]}))
        temporary.replace(media / ".ryokan-franchises.json")

    publish()
    config = f"/Plugins/{GUID}/Configuration"
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=False), 204)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    app.run_task("RefreshLibrary")
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    series, = app.items("Series")
    sid = series["Id"]

    def episodes():
        return {e["ParentIndexNumber"]: e["Id"] for e in app.items("Episode", ParentId=sid)}

    ids = episodes()
    assert set(ids) == {1, 2}
    for name in ("Finished", "Resuming", "Between"):
        user, viewer = users[name]
        viewer.call(f"/UserPlayedItems/{ids[1]}?userId={user}", "POST")
        if name == "Finished":
            viewer.call(f"/UserPlayedItems/{ids[2]}?userId={user}", "POST")
        if name == "Resuming":
            viewer.call(f"/UserItems/{ids[2]}/UserData?userId={user}", "POST",
                        {"PlaybackPositionTicks": 370000000, "IsFavorite": True})

    def snapshot():
        return {(name, item): viewer.call(f"/UserItems/{item}/UserData?userId={user}")
                for name, (user, viewer) in users.items() for item in ids.values()}

    def check(finished=None, between=2, fresh=1):
        expected = {"Finished": finished, "Resuming": 2, "Between": between, "Fresh": fresh}
        for name, (uid, client) in users.items():
            def feed(url):
                return [row["Id"] for row in client.call(url)["Items"] if row.get("SeriesId") == sid]

            resume = feed(f"/UserItems/Resume?userId={uid}&mediaTypes=Video")
            assert resume == ([ids[2]] if name == "Resuming" else []), (name, resume)
            target = [ids[expected[name]]] if expected[name] else []
            next_up = f"/Shows/NextUp?userId={uid}"
            home = feed(next_up)
            series_next = feed(next_up + f"&seriesId={sid}")
            assert home == ([] if name == "Fresh" else target), (name, home, target)
            assert series_next == target, (name, series_next, target)
            step = client.call(f"/RyokanCompanion/Guide/{sid}")["playback"]["next"]
            assert ([step["itemId"].replace("-", "")] if step else []) == target, (name, step)
            if name == "Resuming":
                assert step["positionTicks"] == 370000000

    def arrive(part):
        prior = snapshot()
        (root / part["alias"]).rename(media / part["alias"])
        publish()
        app.run_task("RefreshLibrary")
        wait_for(lambda: len(episodes()) == len(route) + len(extras), 120)
        assert ids.items() <= episodes().items()
        assert prior == snapshot()
        ids.update(episodes())

    check()
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=True), 204)
    extras.append(bonus)
    arrive(bonus)
    check()
    route.insert(0, prequel)
    arrive(prequel)
    check(fresh=4)
    route.append(sequel)
    arrive(sequel)
    check(finished=5, fresh=4)
    for (_, item), data in snapshot().items():
        if item in (ids[3], ids[4], ids[5]):
            assert not data["Played"] and data["PlayCount"] == data["PlaybackPositionTicks"] == 0

    # Play All still starts at the prequel, even for a caught-up viewer.
    user, viewer = users["Finished"]
    queue = viewer.call(f"/Shows/{sid}/Episodes?userId={user}&sortBy=SortName&isMissing=false")
    assert [row["Id"] for row in queue["Items"]] == [ids[i] for i in (4, 1, 2, 5)]

    # Neither a partial prequel, an uncertain link nor an intervening film
    # establishes a complete earlier arc. Keep the first unwatched item.
    registry = root / "config/plugins" / ASSEMBLY / "native-franchise/library-groups.json"

    def refresh(finished, between, fresh):
        publish()
        app.run_task("RefreshLibrary")

        def updated():
            saved = json.loads(registry.read_text())["groups"][0]["guide"]["route"]
            return [(r["aniListId"], r["episodes"], r.get("relatedTo")) for r in saved] == [
                (r["aniListId"], r["episodes"], r.get("relatedTo")) for r in route]

        wait_for(updated, 90)
        check(finished, between, fresh)

    original = snapshot()
    prequel["episodes"] = 2
    refresh(4, 4, 4)
    prequel.update(episodes=1, relatedTo=None)
    refresh(4, 4, 4)
    prequel["relatedTo"] = second["aniListId"]
    route[:2] = [first, prequel]
    refresh(4, 4, 1)
    prequel["relatedTo"] = first["aniListId"]
    route[:2] = [prequel, first]
    refresh(5, 2, 4)
    assert snapshot() == original

    # A deliberate start on the prequel creates a real resume and wins over the new season.
    viewer.call(f"/UserItems/{ids[4]}/UserData?userId={user}", "POST", {"PlaybackPositionTicks": 230000000})
    assert viewer.call(f"/UserItems/Resume?userId={user}&mediaTypes=Video")["Items"][0]["Id"] == ids[4]
    assert viewer.call(f"/Shows/NextUp?userId={user}")["Items"][0]["Id"] == ids[4]
    # An explicitly started bonus belongs in Continue Watching, never in the main route.
    user, viewer = users["Between"]
    viewer.call(f"/UserItems/{ids[3]}/UserData?userId={user}", "POST", {"PlaybackPositionTicks": 230000000})
    assert viewer.call(f"/UserItems/Resume?userId={user}&mediaTypes=Video")["Items"][0]["Id"] == ids[3]
    assert viewer.call(f"/Shows/NextUp?userId={user}")["Items"][0]["Id"] == ids[2]
    print("Verified late optional movie, earlier prequel and sequel with four independent viewers.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
