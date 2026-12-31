"""Verify owner metadata and cover repair on disposable, already grouped series."""
import base64
import json
import subprocess
import uuid
import xml.etree.ElementTree as ET
from urllib.request import Request, urlopen

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, ROOT, Jellyfin, docker, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    password = uuid.uuid4().hex
    admin = app.setup("FixtureAdmin", password)
    viewer = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": uuid.uuid4().hex})["Id"]
    media = root / "media"
    guides = []
    for i, title in enumerate(("Copper Lantern", "Amber Clouds", "Paper Compass", "Green Hill")):
        owner = 970001 + 2 * i
        parts = [release(owner - 1, title + " Prelude", "tv", "prequel", owner),
                 release(owner, title + " Main")]
        guide = group(owner, title, [{"title": "Main", "releases": parts}], parts)
        if i == 1:  # Existing unbound series can repair drift under the new catalog too.
            guide["metadataReleaseIds"] = [owner]
        guide["franchiseId"] = "ryokan:" + uuid.uuid4().hex
        guides.append(guide)
    write_media(root, container, [part for g in guides for part in g["route"]])

    def png(color):
        docker("exec", container, "/usr/lib/jellyfin-ffmpeg/ffmpeg", "-hide_banner", "-loglevel", "error",
               "-f", "lavfi", "-i", f"color=c={color}:s=200x300", "-frames:v", "1", f"/media/{color}.png")
        image = media / f"{color}.png"
        data = image.read_bytes()
        image.unlink()
        return data

    owner_cover, custom_cover, backdrop = png("orange"), png("green"), png("red")
    for g in guides:
        prelude = media / g["route"][0]["alias"] / "tvshow.nfo"
        xml = ET.parse(prelude)
        ET.SubElement(xml.getroot(), "originaltitle").text = "Prelude original"
        ET.SubElement(xml.getroot(), "plot").text = "An earlier chapter"
        ET.SubElement(xml.getroot(), "year").text = "2019"
        xml.write(prelude, encoding="utf-8")
        folder = media / g["route"][1]["alias"]
        poster = folder / "poster.png"
        poster.unlink()  # write_media hardlinks every release cover to the same blue image.
        poster.write_bytes(owner_cover)
        (folder / "backdrop.png").write_bytes(backdrop)
        nfo = folder / "tvshow.nfo"
        xml = ET.parse(nfo)
        for field, value in (("originaltitle", g["title"] + " Original"), ("year", "2021"), ("rating", "8.5"),
                             ("plot", "The owner plot"), ("genre", "Adventure")):
            ET.SubElement(xml.getroot(), field).text = value
        xml.write(nfo, encoding="utf-8")
    sources = {f: f.read_bytes() for pattern in ("*/tvshow.nfo", "*/poster.png", "*/backdrop.png") for f in media.glob(pattern)}
    (media / ".ryokan-franchises.json").write_text(json.dumps({
        "schemaVersion": 1, "franchises": guides, "retirementRevision": 0, "retirements": [],
    }))
    config = f"/Plugins/{GUID}/Configuration"
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=False), 204)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "EnableInternetProviders": False, "SaveLocalMetadata": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    app.run_task("RefreshLibrary")
    app.run_task(PREPARE)

    def check_nfo(path, guide):
        xml = ET.parse(path)
        assert xml.findtext("title") == guide["title"]
        assert {e.get("type"): e.text for e in xml.findall("uniqueid")} == {
            "RyokanFranchise": guide["franchiseId"], "AniList": str(guide["ownerId"])}
        assert xml.findtext("originaltitle") == guide["title"] + " Original", path.read_text()
        assert xml.findtext("year") == "2021" and xml.findtext("rating") == "8.5"
        assert xml.findtext("plot") == "The owner plot" and xml.findtext("genre") == "Adventure"

    native = root / "config/plugins" / ASSEMBLY / "native-franchise"
    preview = native / "preview"
    plan = json.loads((preview / "plan.json").read_text())
    assert len(plan["changes"]) == len(guides) and not plan["held"], plan["held"]
    for i, change in enumerate(plan["changes"]):
        stage = preview / f"{i:04d}"
        check_nfo(stage / "tvshow.nfo", change["next"]["guide"])
        assert (stage / "folder.png").read_bytes() == owner_cover
        assert (stage / "backdrop.png").read_bytes() == backdrop
    app.run_task(ACTIVATE)

    def episodes():
        return sorted((e["SeriesName"], e["ParentIndexNumber"], e["IndexNumber"], e["Id"])
                      for e in app.items("Episode"))

    before = episodes()
    assert len(before) == 2 * len(guides)
    watched, resumed = [next(key for title, season, _, key in before if title == g["title"] and season == 2)
                        for g in guides[:2]]
    app.call(f"/UserPlayedItems/{watched}?userId={admin}", "POST")
    app.call(f"/UserItems/{resumed}/UserData?userId={viewer}", "POST",
             {"PlaybackPositionTicks": 370000000, "IsFavorite": True})

    def progress():
        return [app.call(f"/UserItems/{episode}/UserData?userId={user}")
                for episode, user in ((watched, admin), (resumed, viewer))]

    saved = progress()
    assert saved[0]["Played"] and saved[1]["PlaybackPositionTicks"] == 370000000 and saved[1]["IsFavorite"]
    series = {s["Name"]: s["Id"] for s in app.items("Series")}
    custom, missing, locked, conflict = [series[g["title"]] for g in guides]
    registry = json.loads((native / "library-groups.json").read_text())
    paths = {series[r["layout"]["title"]]: root / r["layout"]["seriesPath"].lstrip("/") / "tvshow.nfo"
             for r in registry["groups"]}

    def item(key):
        return app.call(f"/Items/{key}?userId={admin}")

    # Emulate older groups whose series identity drifted to a different release.
    for g in guides:
        key = series[g["title"]]
        old = item(key)
        wrong = str(g["ownerId"] - 1)
        app.call(f"/Items/{key}", "POST", dict(old, ProviderIds={**old["ProviderIds"], "AniList": wrong},
                 OriginalTitle="Prelude original", ProductionYear=2019, CommunityRating=None, LockData=key == locked), 204)
        assert item(key)["ProviderIds"]["AniList"] == wrong
        assert item(key).get("CommunityRating") is None
        paths[key].write_text(f'<tvshow><title>{g["title"]}</title><plot>The owner plot</plot>'
                              f'<genre>Adventure</genre><uniqueid type="RyokanFranchise">{g["franchiseId"]}'
                              '</uniqueid></tvshow>')
    before_index_update = item(custom)
    protected = {key: paths[key].read_bytes() for key in (locked, conflict)}
    source = media / guides[3]["route"][1]["alias"] / "tvshow.nfo"
    xml = ET.parse(source)
    xml.find("uniqueid").text = str(guides[3]["ownerId"] - 1)
    xml.write(source, encoding="utf-8")
    sources[source] = source.read_bytes()
    # A title can be grouped before the metadata cache supplies its score.
    sparse = media / guides[1]["route"][1]["alias"] / "tvshow.nfo"
    xml = ET.parse(sparse)
    xml.getroot().remove(xml.find("rating"))
    xml.write(sparse, encoding="utf-8")

    def cover(key):
        image, = (i for i in app.call(f"/Items/{key}/Images") if i["ImageType"] == "Primary")
        return (root / image["Path"].lstrip("/")).read_bytes()

    for key in (custom, missing):
        app.call(f"/Items/{key}/Images/Primary", "DELETE", expected=204)
        assert not (paths[key].parent / "folder.png").exists()
    request = Request(f"{base}/Items/{custom}/Images/Primary", data=base64.b64encode(custom_cover), method="POST",
                      headers={"Authorization": f'MediaBrowser Token="{app.token}"', "Content-Type": "image/png"})
    with urlopen(request, timeout=10) as response:
        assert response.status == 204
    assert cover(custom) == custom_cover

    def completed(previous):
        report = app.call("/RyokanCompanion/Health")
        return (report["status"] == "Checked" and not report["running"]
                and report["lastFullCheck"] != previous and report["lastFullCheck"])

    previous = app.call("/RyokanCompanion/Health").get("lastFullCheck")
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=True), 204)
    for scan in range(4):
        app.run_task("RefreshLibrary")
        previous = wait_for(lambda: completed(previous), 120)
        assert episodes() == before and progress() == saved
        for g in guides[:2]:
            key = series[g["title"]]
            if scan or key != missing:
                check_nfo(paths[key], g)
            else:
                assert ET.parse(paths[key]).find("rating") is None
            current = item(key)
            assert current["Name"] == g["title"] and current["ProviderIds"]["AniList"] == str(g["ownerId"])
            assert current["OriginalTitle"] == g["title"] + " Original" and current["ProductionYear"] == 2021
            assert current["Overview"] == "The owner plot"
            assert current.get("CommunityRating") == (None if key == missing and not scan else 8.5)
            assert current["Genres"] == ["Adventure"]
        assert cover(custom) == custom_cover and cover(missing) == owner_cover
        assert item(locked)["LockData"]
        for g in guides[2:]:
            key = series[g["title"]]
            assert paths[key].read_bytes() == protected[key]
            assert item(key)["ProviderIds"]["AniList"] == str(g["ownerId"] - 1)
        if not scan:
            sparse.write_bytes(sources[sparse])
            # Simulate interruption between the generated NFO and the series
            # update. Jellyfin still has the previous provider ID.
            assert ET.parse(paths[custom]).find("uniqueid[@type='AniList']").get("ryokanPrevious")
            committed = paths[custom].read_bytes()
            app.call(f"/Items/{custom}", "POST", before_index_update, 204)
            paths[custom].write_bytes(committed)
            assert item(custom)["ProviderIds"]["AniList"] == before_index_update["ProviderIds"]["AniList"]
            continue
        assert all(path.read_bytes() == data for path, data in sources.items())
        stamps = [path.stat().st_mtime_ns for path in (*paths.values(), paths[missing].parent / "folder.png")]
        if scan == 3:
            assert stamps == initial
        elif scan == 2:
            assert ET.parse(paths[custom]).find("uniqueid[@type='AniList']").get("ryokanPrevious") is None
            initial = stamps
    # Older release files can lack the synopsis and genre present in the
    # grouped metadata. The season still has its verified local synopsis.
    legacy = media / guides[0]["route"][1]["alias"] / "tvshow.nfo"
    xml = ET.parse(legacy)
    for field in ("plot", "genre"):
        xml.getroot().remove(xml.find(field))
    xml.write(legacy, encoding="utf-8")
    sources[legacy] = legacy.read_bytes()
    # Older generated sidecars only identified the catalog owner. Verify that
    # exact source before moving to an earlier main release. Leave edits alone.
    xml = ET.parse(paths[custom])
    binding = xml.find("uniqueid[@type='AniList']")
    for key in ("ryokanSource", "ryokanFields"):
        binding.attrib.pop(key, None)
    app.call(f"/Items/{custom}", "POST", dict(item(custom), Genres=["Adventure", "Comedy"]), 204)
    xml.write(paths[custom], encoding="utf-8")
    xml = ET.parse(paths[missing])
    # The preceding version only stamped the complete set of fields.
    xml.find("uniqueid[@type='AniList']").attrib.pop("ryokanFields")
    app.call(f"/Items/{missing}", "POST", dict(item(missing), Overview="Viewer edit"), 204)
    # Keep Companion's original sidecar to simulate an index-only edit.
    xml.write(paths[missing], encoding="utf-8")
    for guide in guides[:2]:
        guide["metadataReleaseIds"] = [part["aniListId"] for part in guide["route"]]
    (media / ".ryokan-franchises.json").write_text(json.dumps({
        "schemaVersion": 1, "franchises": guides, "retirementRevision": 0, "retirements": [],
    }))
    app.run_task("RefreshLibrary")
    previous = wait_for(lambda: completed(previous), 120)
    current = item(custom)
    expected = str(guides[0]["route"][0]["aniListId"])
    assert current["ProviderIds"]["AniList"] == expected and current["ProductionYear"] == 2019
    assert current["Overview"] == "An earlier chapter" and not current.get("CommunityRating")
    assert ET.parse(paths[custom]).findtext("uniqueid[@type='AniList']") == expected
    assert current["Genres"] == ["Adventure", "Comedy"], current["Genres"]
    assert [g.text for g in ET.parse(paths[custom]).findall("genre")] == current["Genres"]
    assert item(missing)["Overview"] == "Viewer edit"
    assert item(missing)["ProductionYear"] == 2019
    assert ET.parse(paths[missing]).findtext("plot") == "Viewer edit"
    report = app.call("/RyokanCompanion/Health")
    left = {r["title"]: r["fields"] for r in report["protectedMetadata"]}
    assert "Additional genres" in left[guides[0]["title"]]
    assert "Synopsis" in left[guides[1]["title"]]
    assert not any(i["title"] in left for i in report["issues"])
    mismatch, = [i for i in report["issues"] if i["title"] == guides[3]["title"]]
    assert mismatch["review"] and mismatch["fields"] == ["Main release provider ID"]
    assert cover(custom) == custom_cover and cover(missing) == owner_cover
    assert episodes() == before and progress() == saved
    assert all(path.read_bytes() == data for path, data in sources.items())

    def scan_again():
        nonlocal previous
        app.run_task("RefreshLibrary")
        previous = wait_for(lambda: completed(previous), 120)
        assert cover(custom) == custom_cover and cover(missing) == owner_cover
        assert progress() == saved and episodes() == before
        return app.call("/RyokanCompanion/Health")

    # A second source change must not turn a preserved user value into a
    # generated field. Lock only the overview, not the entire series.
    xml = ET.parse(paths[custom])
    app.call(f"/Items/{custom}", "POST", dict(item(custom), LockedFields=["Overview"]), 204)
    xml.write(paths[custom], encoding="utf-8")
    for guide in guides[:2]:
        guide["metadataReleaseIds"] = [guide["ownerId"]]
    (media / ".ryokan-franchises.json").write_text(json.dumps({
        "schemaVersion": 1, "franchises": guides, "retirementRevision": 0, "retirements": [],
    }))
    prior = item(custom)
    scan_again()
    assert item(custom)["Overview"] == "An earlier chapter"
    assert item(custom)["CommunityRating"] == 8.5 and "Comedy" in item(custom)["Genres"]
    assert item(missing)["Overview"] == "Viewer edit" and item(missing)["ProductionYear"] == 2021
    # Retry after committing the sidecar with an unrelated field locked.
    committed = paths[custom].read_bytes()
    app.call(f"/Items/{custom}", "POST", prior, 204)
    paths[custom].write_bytes(committed)
    scan_again()
    assert item(custom)["CommunityRating"] == 8.5 and item(custom)["Overview"] == "An earlier chapter"
    assert "Overview" in item(custom)["LockedFields"]

    # A genuine conflict holds only the affected field. Other fields can
    # still advance, and a local genre removal does not freeze future genres.
    xml = ET.parse(paths[missing])
    xml.find("plot").text = "Sidecar edit"
    app.call(f"/Items/{missing}", "POST", dict(item(missing), Overview="Index edit", Genres=[]), 204)
    xml.write(paths[missing], encoding="utf-8")
    xml = ET.parse(sparse)
    xml.find("rating").text = "9.1"
    ET.SubElement(xml.getroot(), "genre").text = "Fantasy"
    xml.write(sparse, encoding="utf-8")
    new_source = sparse.read_bytes()
    xml = ET.parse(legacy)
    xml.find("rating").text = "9.2"
    ET.SubElement(xml.getroot(), "genre").text = "Adventure"
    xml.write(legacy, encoding="utf-8")
    old = item(custom)
    report = scan_again()
    assert item(custom)["CommunityRating"] == 9.2
    issue, = [i for i in report["issues"] if i["title"] == guides[1]["title"]]
    assert issue["review"] and issue["kind"] == "Metadata" and issue["fields"] == ["Synopsis"]
    assert item(missing)["Overview"] == "Index edit" and ET.parse(paths[missing]).findtext("plot") == "Sidecar edit"
    assert item(missing)["CommunityRating"] == 9.1 and item(missing)["Genres"] == ["Fantasy"]
    if args.playwright:
        subprocess.run(["node", str(ROOT / "tests/health_browser.cjs")], check=True, text=True, input=json.dumps({
            "base": base, "username": "FixtureAdmin", "password": password, "review": True,
            "metadata": guides[1]["title"], "playwright": str(args.playwright.resolve()),
        }))
    xml = ET.parse(paths[missing])
    xml.find("plot").text = "Index edit"
    xml.write(paths[missing], encoding="utf-8")
    # The same provider may have an interrupted rating update with a
    # concurrent genre edit. Never adopt the old rating as a manual edit.
    committed = paths[custom].read_bytes()
    app.call(f"/Items/{custom}", "POST", dict(old, Genres=["Adventure", "Mystery"]), 204)
    paths[custom].write_bytes(committed)
    report = scan_again()
    assert not any(i["title"] == guides[1]["title"] for i in report["issues"])
    assert item(missing)["Overview"] == "Index edit" and item(missing)["Genres"] == ["Fantasy"]
    assert item(custom)["CommunityRating"] == 9.2 and item(custom)["Genres"] == ["Adventure", "Mystery"]
    assert new_source == sparse.read_bytes()

    # A legacy group with no provider receipt keeps edits on both sides.
    xml = ET.parse(paths[missing])
    xml.getroot().remove(xml.find("uniqueid[@type='AniList']"))
    xml.find("title").text = "Local name"
    ET.SubElement(xml.getroot(), "genre").text = "Music"
    app.call(f"/Items/{missing}", "POST", dict(item(missing), Name="Local name", Genres=["Fantasy", "Music"]), 204)
    # A provider mismatch with no supporting season evidence must not
    # erase a custom index-only value just because the group NFO is sparse.
    xml2 = ET.parse(paths[custom])
    xml2.getroot().remove(xml2.find("uniqueid[@type='AniList']"))
    xml2.getroot().remove(xml2.find("originaltitle"))
    current = item(custom)
    app.call(f"/Items/{custom}", "POST", dict(current, OriginalTitle="Local original", LockedFields=[],
             ProviderIds={**current["ProviderIds"], "AniList": "990099"}), 204)
    xml2.write(paths[custom], encoding="utf-8")
    xml.write(paths[missing], encoding="utf-8")
    app.run_task("RefreshLibrary")
    wait_for(lambda: completed(previous), 120)
    current = item(missing)
    assert current["Name"] == "Local name" and current["Overview"] == "Index edit" and "Music" in current["Genres"]
    assert ET.parse(paths[missing]).findtext("title") == "Local name"
    assert item(custom)["OriginalTitle"] == "Local original" and cover(custom) == custom_cover
    assert item(custom)["ProviderIds"]["AniList"] == str(guides[0]["ownerId"])
    assert cover(missing) == owner_cover and progress() == saved
    assert sorted(row[1:] for row in episodes()) == sorted(row[1:] for row in before)
    print("Verified source changes, local edits, conflict resolution, locks, artwork, IDs and viewer progress.")


if __name__ == "__main__":
    main(run, install_current=True)
