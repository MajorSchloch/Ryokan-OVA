"""Check native series names, cached child labels and two viewers on disposable Jellyfin."""
import json
import uuid
import xml.etree.ElementTree as ET
from xml.sax.saxutils import escape

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, Jellyfin, docker, fixture_url, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    admin = app.setup("FixtureAdmin", uuid.uuid4().hex)
    viewer = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": uuid.uuid4().hex})["Id"]
    media = root / "media"
    catalog = media / ".ryokan-franchises.json"
    registry = root / "config/plugins" / ASSEMBLY / "native-franchise/library-groups.json"
    guides = []
    # Old registration, source TV title, published display name.
    corrections = [
        ("Bridge+West", "Bridge/West: Moonlit Road", "Bridge"),
        ("SUNRISE -A new adventure!", "SUNRISE -A new adventure!", "Sunrise"),
        ("The Last Signal", "The Last Signal", "Signal & Echo"),
        ("Water+Wind", "Water/Wind", "Water"),
    ]
    cases = corrections + [
        ("My own shelf", "Local Story", "Local"),
        ("Grove", "Grove Road: Another Day", "G"),
        ("Winter Sky", "Winter Sky", "Winter"),
        ("Light House", "Light House", "Light"),
        ("Cloud Flight", "Cloud Flight", "Cloud"),
    ]
    for i, (old, title, _) in enumerate(cases):
        owner = 980001 + i * 2
        story = release(owner, title)
        story["alias"] = story["alias"].replace("/", "+")
        parts = [story, release(owner + 1, f"Journey {i}", "tv", "sequel", owner)]
        guide = group(owner, old, [{"title": "Main", "releases": parts}], parts)
        guide.update(franchiseId="ryokan:" + uuid.uuid4().hex, metadataReleaseIds=[owner], curatedReleaseOrder=True)
        guides.append(guide)
    write_media(root, container, [part for g in guides for part in g["route"]])

    def publish():
        temp = catalog.with_suffix(".tmp")
        temp.write_text(json.dumps({"schemaVersion": 1, "franchises": guides, "retirements": [], "retirementRevision": 0}))
        temp.replace(catalog)

    def automatic(value):
        url = f"/Plugins/{GUID}/Configuration"
        app.call(url, "POST", dict(app.call(url), EnableAutomaticUpdates=value), 204)

    publish()
    automatic(False)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "EnableInternetProviders": False, "SaveLocalMetadata": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    app.run_task("RefreshLibrary")
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    series = {s["Name"]: s["Id"] for s in app.items("Series")}
    ids = [series[old] for old, _, _ in cases]
    assert len(series) == len(cases)
    locked = f"/Items/{series['Winter Sky']}"
    app.call(locked, "POST", dict(app.call(f"{locked}?userId={admin}"), LockData=True), 204)
    episodes = app.items("Episode", ParentId=series["Bridge+West"])
    watched, resumed = (e["Id"] for e in episodes)
    app.call(f"/UserPlayedItems/{watched}?userId={admin}", "POST")
    app.call(f"/UserItems/{resumed}/UserData?userId={viewer}", "POST",
             {"PlaybackPositionTicks": 370000000, "IsFavorite": True})

    def progress():
        result = []
        for user, item in ((admin, watched), (viewer, resumed)):
            data = app.call(f"/UserItems/{item}/UserData?userId={user}")
            result.append({k: data.get(k) for k in ("Played", "PlayCount", "LastPlayedDate", "IsFavorite", "PlaybackPositionTicks")})
        return result

    saved = progress()
    assert saved[0]["Played"] and saved[0]["PlayCount"] and saved[0]["LastPlayedDate"]
    assert saved[1]["PlaybackPositionTicks"] == 370000000 and saved[1]["IsFavorite"]
    layouts = {g["layout"]["title"]: g["layout"] for g in json.loads(registry.read_bytes())["groups"]}
    nfos = [root / layouts[old]["seriesPath"].lstrip("/") / "tvshow.nfo" for old, _, _ in cases]
    before = [path.read_bytes() for path in nfos]
    children = {c["Id"]: (c["SeriesId"], c["Name"]) for c in app.items("Season,Episode")}
    assert len(children) == len(cases) * 4

    for guide, (old, _, name) in zip(guides, cases):
        guide["title"] = name
        if old == "Light House":
            guide["metadataReleaseIds"] = []  # No verified main release.
        if old == "Cloud Flight":
            guide["curatedReleaseOrder"] = False
    publish()
    automatic(True)
    changed = {old: name for old, _, name in corrections}
    expected = {key: changed.get(old, old) for old, key in series.items()}

    def check():
        previous = app.call("/RyokanCompanion/Health").get("lastFullCheck")
        app.run_task("RefreshLibrary")
        wait_for(lambda: (r := app.call("/RyokanCompanion/Health"))["status"] == "Checked"
                 and not r["running"] and r["lastFullCheck"] != previous, 120)
        names = {s["Id"]: s["Name"] for s in app.items("Series")}
        assert names == expected, names
        rows = app.items("Season,Episode")
        assert {c["Id"]: (c["SeriesId"], c["Name"]) for c in rows} == children
        assert all(c["SeriesName"] == expected[c["SeriesId"]] for c in rows)
        latest = app.call(f"/Items/Latest?userId={viewer}&groupItems=false&limit=50")
        assert latest and all(c["SeriesName"] == expected[c["SeriesId"]] for c in latest)
        assert progress() == saved
        groups = json.loads(registry.read_bytes())["groups"]
        assert {g["layout"]["title"]: g["layout"] for g in groups} == layouts
        assert {g["layout"]["title"]: g["correctedTitle"] for g in groups if g.get("correctedTitle")} == changed
        for i, path in enumerate(nfos):
            old = cases[i][0]
            name = expected[ids[i]]
            assert ET.parse(path).findtext("title") == name
            assert path.read_bytes() == before[i].replace(
                f"<title>{escape(old)}</title>".encode(), f"<title>{escape(name)}</title>".encode())

    check()
    stamps = [path.stat().st_mtime_ns for path in nfos]
    docker("restart", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    check()
    assert [path.stat().st_mtime_ns for path in nfos] == stamps
    print("Verified native display names and child labels, preserved local and locked names, IDs and both viewers after restart.")


if __name__ == "__main__":
    main(run, install_current=True)
