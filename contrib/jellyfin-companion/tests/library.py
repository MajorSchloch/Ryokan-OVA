"""Verify multiple native franchises, a pilot upgrade, and append-only changes."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import uuid

from verify import ASSEMBLY, ROOT, Jellyfin, docker, fixture_url, main, wait_for, write_media

PREPARE = "RyokanCompanionPrepareLibrary"
ACTIVATE = "RyokanCompanionActivateLibrary"


def release(id, title, format="tv", relation="main", target=None, source=None):
    return {"aniListId": id, "title": title, "format": format, "relation": relation,
            "relatedTo": target, "sourceProviderId": id if source is None else source,
            "alias": title.replace(":", " -")}


def group(id, title, sections, route=()):
    releases = [item for section in sections for item in section["releases"]]
    return {"schemaVersion": 1, "franchiseId": f"anilist:{id}", "ownerId": id, "title": title,
            "routeLabel": "Watch sequence" if route else None, "route": list(route),
            "optionalBranches": [], "storylines": sections,
            "releaseOrder": [item["aniListId"] for item in releases]}


def run(args, root, container, base):
    assert args.legacy, "Pass the installed 0.2.0 companion DLL with --legacy."
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    username, password = "AnimeFixture", uuid.uuid4().hex
    user = app.setup(username, password)
    monogatari = [release(5081, "Bakemonogatari"),
                  release(9260, "Kizumonogatari Part 1: Tekketsu", "movie", "prequel", 5081)]
    darker = [release(2025, "Darker than Black"),
              release(7338, "Darker than Black: Origins", "ova", "prequel", 6573),
              release(6573, "Darker than Black: Gemini of the Meteor", "tv", "sequel", 2025)]
    bonus = release(4182, "Darker than Black: Bonus", "special", "side-story", 2025)
    demon = [release(101922, "Demon Slayer"),
             release(112151, "Demon Slayer: Mugen Train", "movie", "sequel", 101922)]
    unrelated = [release(500000, "Unrelated Anime")]
    held = [release(550001, "Held Release A"), release(550002, "Held Release B", source=550003)]
    write_media(root, container, monogatari + darker + demon + unrelated + held)
    plugins = root / "config/plugins"
    data_dir = plugins / ASSEMBLY
    data_dir.mkdir(exist_ok=True)
    shutil.copy2(ROOT / "examples/monogatari.json", data_dir / "franchise.json")
    plugin = plugins / "RyokanCompanion" / args.dll.name
    app.call(
        "/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false",
        "POST",
        {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableInternetProviders": False,
                            "EnableAutomaticSeriesGrouping": False,
                            "TypeOptions": [{"Type": kind, "MetadataFetchers": [], "ImageFetchers": []}
                                            for kind in ("Series", "Season", "Episode")]}},
        204,
    )
    app.run_task("RefreshLibrary")
    original = {item["Name"]: item["Id"] for item in app.items("Series")}

    def episodes(id):
        return {item["IndexNumber"]: item for item in app.items("Episode", ParentId=id)}

    def userdata(id):
        return f"/UserItems/{id}/UserData?userId={user}"

    old_resume = episodes(original["Darker than Black: Origins"])[1]["Id"]
    app.call(userdata(old_resume), "POST", {"Played": False, "PlaybackPositionTicks": 380000000})
    app.run_task("RyokanCompanionSync")
    app.run_task("RyokanCompanionActivate")
    native = {item["Name"]: item["Id"] for item in app.items("Series")}
    pilot = native["Monogatari"]
    pilot_episodes = {item["Id"] for item in app.items("Episode", ParentId=pilot)}
    watched_pilot = next(iter(pilot_episodes))
    app.call(f"/UserPlayedItems/{watched_pilot}?userId={user}", "POST")

    catalog = {"schemaVersion": 1, "franchises": [
        group(5081, "Monogatari", [{"title": "Prequel films", "releases": monogatari}], monogatari),
        group(2025, "Darker than Black", [
            {"title": "Main story", "releases": darker},
            {"title": "Side stories and recaps", "releases": [bonus]}], darker),
        group(101922, "Demon Slayer", [{"title": "Story sequence", "releases": demon}], demon),
        group(550001, "Ambiguous Franchise", [{"title": "Related releases", "releases": held}]),
    ]}
    manifest = root / "media/.ryokan-franchises.json"
    manifest.write_text(json.dumps(catalog))
    docker("stop", container)
    shutil.copy2(args.dll, plugin)
    docker("start", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")

    app.run_task(PREPARE)
    preview = data_dir / "native-franchise/preview"
    plan = json.loads((preview / "plan.json").read_text())
    assert len(plan["changes"]) == 3 and len(plan["held"]) == 1, plan["held"]
    assert "Ambiguous Franchise" in plan["held"][0]
    assert {item["Name"]: item["Id"] for item in app.items("Series")} == native

    staged = next(index for index, entry in enumerate(plan["changes"])
                  if entry["next"]["layout"]["title"] == "Darker than Black")
    nfo = preview / f"{staged:04d}/tvshow.nfo"
    original_nfo = nfo.read_text()
    nfo.write_text(original_nfo.replace("<title>Darker than Black</title>", "<title>Bad staged title</title>"))
    app.run_task(ACTIVATE, status="Failed")
    try:
        wait_for(lambda: {item["Name"]: item["Id"] for item in app.items("Series")} == native)
    except AssertionError:
        print("Original titles and pilot", native, flush=True)
        print("Titles after rollback", {item["Name"]: item["Id"] for item in app.items("Series")}, flush=True)
        print(docker("logs", "--tail", "80", container)[-12000:], flush=True)
        raise
    assert app.call(userdata(watched_pilot))["Played"]
    nfo.write_text(original_nfo)

    app.run_task(ACTIVATE)
    after = {item["Name"]: item["Id"] for item in app.items("Series")}
    assert set(after) == {"Monogatari", "Darker than Black", "Demon Slayer", "Unrelated Anime", "Held Release A", "Held Release B"}
    assert after["Monogatari"] == pilot and after["Unrelated Anime"] == original["Unrelated Anime"]
    assert {item["Id"] for item in app.items("Episode", ParentId=pilot)} == pilot_episodes
    assert app.call(userdata(watched_pilot))["Played"]
    assert not app.items("BoxSet")

    def seasons(id):
        return {item["IndexNumber"]: (item["Name"], item["Id"]) for item in app.items("Season", ParentId=id)}

    dtb = after["Darker than Black"]
    dtb_seasons = seasons(dtb)
    assert [dtb_seasons[slot][0] for slot in (1, 2, 3)] == [darker[0]["title"], darker[1]["title"] + " (OVA)", darker[2]["title"]]
    assert seasons(after["Demon Slayer"])[2][0] == "Demon Slayer: Mugen Train (Movie)"
    resumed = episodes(dtb_seasons[2][1])[1]["Id"]
    assert app.call(userdata(resumed))["PlaybackPositionTicks"] == 380000000

    guide = app.call(f"/RyokanCompanion/Guide/{dtb}")
    assert [section["title"] for section in guide["storylines"]] == ["Main story", "Side stories and recaps"]
    assert guide["storylines"][0]["releases"][1]["format"] == "OVA"
    assert guide["storylines"][1]["releases"][0]["itemId"] is None
    assert app.call(f"/RyokanCompanion/Guide/{pilot}")["routeLabel"] == "First watch"
    print("Verified multiple native franchises, film and OVA labels, pilot progress, and a held ambiguous group.", flush=True)

    originals = root / "media/Darker than Black/Season 01"
    example = next(originals.glob("*.mp4"))
    os.link(example, originals / "Darker than Black S01E02.mp4")
    bonus_path = root / "media" / bonus["alias"] / "Season 01"
    bonus_path.mkdir(parents=True)
    os.link(example, bonus_path / "Darker than Black Bonus S01E01.mp4")
    (bonus_path.parent / "tvshow.nfo").write_text(
        '<tvshow><title>Darker than Black: Bonus</title><uniqueid type="AniList">4182</uniqueid></tvshow>'
    )
    catalog["franchises"][1]["releaseOrder"] = [4182, 2025, 7338, 6573]
    manifest.write_text(json.dumps(catalog))
    app.run_task("RefreshLibrary")
    visible = app.items("Series", Fields="Path")
    source = next((item for item in visible if item["Path"] == "/media/Darker than Black"), None)
    assert source is not None, [(item["Name"], item["Path"]) for item in visible]
    new_watched = episodes(source["Id"])[2]["Id"]
    app.call(f"/UserPlayedItems/{new_watched}?userId={user}", "POST")
    first = episodes(dtb_seasons[1][1])[1]["Id"]

    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    appended = seasons(dtb)
    assert {index: appended[index] for index in dtb_seasons} == dtb_seasons
    assert appended[4][0] == "Darker than Black: Bonus (Special)"
    eps = episodes(dtb_seasons[1][1])
    assert eps[1]["Id"] == first and app.call(userdata(eps[2]["Id"]))["Played"]
    assert app.call(userdata(resumed))["PlaybackPositionTicks"] == 380000000
    assert {item["Name"]: item["Id"] for item in app.items("Series")} == after
    print("Verified new releases and episodes append without changing existing IDs or progress.", flush=True)

    docker("restart", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    app.run_task("RefreshLibrary")
    assert {item["Name"]: item["Id"] for item in app.items("Series")} == after
    assert app.call(userdata(eps[2]["Id"]))["Played"] and app.call(userdata(resumed))["PlaybackPositionTicks"] == 380000000
    print("Verified the library groups and saved progress after a server restart.", flush=True)

    if args.playwright:
        settings = root / "library-browser.json"
        settings.write_text(json.dumps({"base": app.base, "username": username, "password": password,
                                       "seriesId": dtb, "ovaId": dtb_seasons[2][1],
                                       "playwright": str(args.playwright.resolve()),
                                       "output": str(args.output.resolve()) if args.output else None}))
        settings.chmod(0o600)
        subprocess.run(["node", str(ROOT / "tests/library_browser.cjs"), str(settings)], check=True)


if __name__ == "__main__":
    main(run)
