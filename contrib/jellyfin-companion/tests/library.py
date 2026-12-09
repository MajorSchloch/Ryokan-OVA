"""Verify multiple native franchises, a pilot upgrade, and append-only changes."""
import base64
import json
import os
from pathlib import Path
import shutil
import subprocess
import time
from urllib.request import Request, urlopen
import uuid

from verify import ASSEMBLY, GUID, ROOT, Jellyfin, docker, fixture_url, main, wait_for, write_media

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
    for entry, count in zip(darker, (1, 4, 1)):
        entry["episodes"] = count
    demon[0]["episodes"] = 3
    ova_folder = root / "media" / darker[1]["alias"] / "Season 01"
    first_ova, = ova_folder.glob("*.mp4")
    for number in (2, 3, 4):
        os.link(first_ova, ova_folder / first_ova.name.replace("S01E01", f"S01E{number:02}"))
    special_owner = root / "media" / demon[0]["alias"]
    special = special_owner / "Specials" / "Bonus ending S00E01.mp4"
    special.parent.mkdir()
    os.link(next((special_owner / "Season 01").glob("*.mp4")), special)
    special.with_suffix(".nfo").write_text(
        "<episodedetails><title>Bonus ending</title><season>0</season><episode>1</episode></episodedetails>"
    )
    # Exercise the metadata cache path without providing any source sidecar.
    poster = special_owner / "poster.png"
    poster_bytes = poster.read_bytes()
    poster.unlink()
    plugins = root / "config/plugins"
    data_dir = plugins / ASSEMBLY
    data_dir.mkdir(exist_ok=True)
    shutil.copy2(ROOT / "examples/monogatari.json", data_dir / "franchise.json")
    plugin = plugins / "RyokanCompanion" / args.dll.name
    app.call(
        "/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false",
        "POST",
        {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableInternetProviders": False, "SaveLocalMetadata": False,
                            "EnableAutomaticSeriesGrouping": False,
                            "TypeOptions": [{"Type": kind, "MetadataFetchers": [], "ImageFetchers": []}
                                            for kind in ("Series", "Season", "Episode")]}},
        204,
    )
    app.run_task("RefreshLibrary")
    original = {item["Name"]: item["Id"] for item in app.items("Series")}
    special_series = original[demon[0]["title"]]
    request = Request(f"{base}/Items/{special_series}/Images/Primary", data=base64.b64encode(poster_bytes), method="POST",
                      headers={"Authorization": f'MediaBrowser Token="{app.token}"', "Content-Type": "image/png"})
    with urlopen(request, timeout=10) as response:
        assert response.status == 204
    image, = (item for item in app.call(f"/Items/{special_series}/Images") if item["ImageType"] == "Primary")
    assert image["Path"].startswith("/config/") and not poster.exists()

    def episodes(id):
        return {item["IndexNumber"]: item for item in app.items("Episode", ParentId=id)}

    def userdata(id):
        return f"/UserItems/{id}/UserData?userId={user}"

    old_resume = episodes(original["Darker than Black: Origins"])[1]["Id"]
    old_watched = episodes(original["Darker than Black: Gemini of the Meteor"])[1]["Id"]
    app.call(userdata(old_resume), "POST", {"Played": False, "PlaybackPositionTicks": 380000000, "IsFavorite": True})
    app.call(f"/UserPlayedItems/{old_watched}?userId={user}", "POST")

    def progress(id):
        data = app.call(userdata(id))
        return {key: data.get(key) for key in ("Played", "PlaybackPositionTicks", "PlayCount", "LastPlayedDate", "IsFavorite")}

    old_special, = (item for item in app.items("Episode", ParentId=special_series) if item["ParentIndexNumber"] == 0)
    app.call(userdata(old_special["Id"]), "POST", {"Played": False, "PlaybackPositionTicks": 120000000})
    special_progress = progress(old_special["Id"])
    prior_progress = {id: progress(id) for id in (old_resume, old_watched)}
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
    catalog["franchises"][1]["optionalBranches"] = [{"title": "Optional on this route", "releases": [bonus]}]
    matched = release(580001, "Alternate ending", "special", "alternate", 101922)
    unmatched = release(580002, "Different ending", "special", "alternate", 101922)
    identified = release(580003, "Indexed special", "special", "side-story", 101922)
    identified["episodes"] = 1
    for entry, title in [(matched, "Bonus ending"), (unmatched, "A different title")]:
        entry["specialSource"] = {"parentId": 101922, "episode": 1, "title": title}
    special_releases = [matched, unmatched, identified]
    catalog["franchises"][2]["optionalBranches"] = [{"title": "Endings", "releases": special_releases}]
    catalog["franchises"][2]["releaseOrder"].extend(r["aniListId"] for r in special_releases)
    def write_catalog():
        # Publish from inside the container so the scanner sees a complete new catalog.
        subprocess.run(["docker", "exec", "-i", container, "sh", "-c",
                        "cat > /media/.ryokan-franchises.tmp && mv -f /media/.ryokan-franchises.tmp /media/.ryokan-franchises.json"],
                       input=json.dumps(catalog), text=True, check=True)

    write_catalog()
    gate_build = root / "scan-gate"
    subprocess.run(["dotnet", "build", str(ROOT / "tests/scan-gate/ScanGate.csproj"),
                    "-c", "Release", "--artifacts-path", str(root / "artifacts"), "-o", str(gate_build)], check=True)
    test_plugin = plugins / "RyokanScanGate"
    gate = root / "config/cutover-test"
    docker("stop", container)
    shutil.copy2(args.dll, plugin)
    test_plugin.mkdir()
    gate.mkdir()
    shutil.copy2(gate_build / "ScanGate.dll", test_plugin / "ScanGate.dll")
    docker("start", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")

    # The next checks deliberately leave human previews open and interrupt activations.
    config_path = f"/Plugins/{GUID}/Configuration"
    config = app.call(config_path)
    assert config["EnableAutomaticUpdates"]
    app.call(config_path, "POST", dict(config, EnableAutomaticUpdates=False), 204)
    app.run_task(PREPARE)
    preview = data_dir / "native-franchise/preview"
    plan = json.loads((preview / "plan.json").read_text())
    assert len(plan["changes"]) == 3 and len(plan["held"]) == 1, plan["held"]
    assert "Ambiguous Franchise" in plan["held"][0]
    special_stage, special_layout = next((index, entry["next"]["layout"]) for index, entry in enumerate(plan["changes"])
                                         if entry["next"]["layout"]["title"] == "Demon Slayer")
    copied_poster = preview / f"{special_stage:04d}/folder.png"
    assert not copied_poster.is_symlink() and copied_poster.read_bytes() == poster_bytes
    bonus_season, = (season for season in special_layout["seasons"] if season.get("isSpecials"))
    assert bonus_season["aniListId"] == demon[0]["aniListId"] and len(bonus_season["videos"]) == 1
    assert {item["Name"]: item["Id"] for item in app.items("Series")} == native

    def set_scope(ids):
        config = app.call(config_path)
        config["PreviewFranchiseIds"] = ids
        app.call(config_path, "POST", config, 204)
        assert app.call(config_path)["PreviewFranchiseIds"] == ids

    scope = [catalog["franchises"][1]["franchiseId"]]
    set_scope(["anilist:900000"])
    result = app.run_task(PREPARE, status="Failed")
    assert "franchise in the Ryokan catalog" in result["ErrorMessage"]
    assert json.loads((preview / "plan.json").read_text()) == plan
    set_scope(scope)
    result = app.run_task(ACTIVATE, status="Failed")
    assert "configured franchise scope" in result["ErrorMessage"]
    assert {item["Name"]: item["Id"] for item in app.items("Series")} == native

    # An unselected franchise can still share an original folder with the selected one.
    held_alias = held[0]["alias"]
    held[0]["alias"] = darker[0]["alias"]
    write_catalog()
    app.run_task(PREPARE)
    conflicted = json.loads((preview / "plan.json").read_text())
    assert not conflicted["changes"] and "alias appears more than once" in conflicted["held"][0]
    held[0]["alias"] = held_alias
    write_catalog()

    app.run_task(PREPARE)
    plan = json.loads((preview / "plan.json").read_text())
    assert plan["previewFranchiseIds"] == scope
    assert [entry["next"]["guide"]["franchiseId"] for entry in plan["changes"]] == scope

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

    registry = preview.parent / "library-groups.json"

    def during_scan(action, before_publish=False):
        for name in ("entered", "finished", "release", "before-publish"):
            (gate / name).unlink(missing_ok=True)
        if before_publish:
            (gate / "before-publish").touch()
        (gate / "arm").write_text(plan["id"])
        task = next(task for task in app.call("/ScheduledTasks") if task["Key"] == ACTIVATE)
        route = f"/ScheduledTasks/Running/{task['Id']}"
        app.call(route, "POST", expected=204)
        wait_for(lambda: (gate / "entered").exists())
        action(route)

        def finished():
            current = app.call(f"/ScheduledTasks/{task['Id']}")
            result = current.get("LastExecutionResult")
            return result if current["State"] == "Idle" and result != task.get("LastExecutionResult") else None

        return wait_for(finished, seconds=90)

    def interrupt_cutover(cancel_activation):
        def interrupt(route):
            assert not app.items("Episode", Ids=",".join(prior_progress))
            if cancel_activation:
                app.call(route, "DELETE", expected=204)
                wait_for(lambda: json.loads(registry.read_text())["revision"] == plan["previousRevision"])
                (gate / "release").touch()
            else:
                app.call("/Library/Refresh", "POST", expected=204)

        return during_scan(interrupt)

    result = interrupt_cutover(cancel_activation=True)
    assert result["Status"] == "Cancelled", result
    assert not (preview / "applying").exists() and not (preview / "rollback.json").exists()
    assert {item["Name"]: item["Id"] for item in app.items("Series")} == native
    assert {id: progress(id) for id in prior_progress} == prior_progress
    print("Verified rollback after Jellyfin removed originals, including exact watched and resume state.", flush=True)

    result = interrupt_cutover(cancel_activation=False)
    assert result["Status"] == "Completed", result
    assert (gate / "finished").read_text() == "cancelled"
    print("Verified that a replacement library refresh completes the cutover.", flush=True)

    scoped = {item["Name"]: item["Id"] for item in app.items("Series")}
    assert scoped["Darker than Black"] != native["Darker than Black"]
    assert all(scoped[release["title"]] == native[release["title"]] for release in demon + held)
    assert scoped["Monogatari"] == pilot
    set_scope([])
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    after = {item["Name"]: item["Id"] for item in app.items("Series")}
    assert set(after) == {"Monogatari", "Darker than Black", "Demon Slayer", "Unrelated Anime", "Held Release A", "Held Release B"}
    assert after["Monogatari"] == pilot and after["Unrelated Anime"] == original["Unrelated Anime"]
    assert after["Darker than Black"] == scoped["Darker than Black"]
    assert {item["Id"] for item in app.items("Episode", ParentId=pilot)} == pilot_episodes
    assert app.call(userdata(watched_pilot))["Played"]
    assert not app.items("BoxSet")

    def seasons(id):
        return {item["IndexNumber"]: (item["Name"], item["Id"]) for item in app.items("Season", ParentId=id)}

    dtb = after["Darker than Black"]
    dtb_seasons = seasons(dtb)
    initial_dtb_count = sum(len(episodes(season_id)) for _, season_id in dtb_seasons.values())
    assert [dtb_seasons[slot][0] for slot in (1, 2, 3)] == [darker[0]["title"], darker[1]["title"] + " (OVA)", darker[2]["title"]]
    demon_seasons = seasons(after["Demon Slayer"])
    assert demon_seasons[2][0] == "Demon Slayer (Specials)" and demon_seasons[3][0] == "Demon Slayer: Mugen Train (Movie)"
    special_episode = episodes(demon_seasons[2][1])[1]
    assert special_episode["Name"] == "Bonus ending" and progress(special_episode["Id"]) == special_progress
    demon_poster, = (image for image in app.call(f"/Items/{after['Demon Slayer']}/Images") if image["ImageType"] == "Primary")
    assert demon_poster["Path"].endswith("/folder.png")
    guide_target = app.call(f"/RyokanCompanion/Guide/{after['Demon Slayer']}")["storylines"][0]["releases"][0]["itemId"]
    assert guide_target and uuid.UUID(guide_target) == uuid.UUID(demon_seasons[1][1])
    resumed = episodes(dtb_seasons[2][1])[1]["Id"]
    watched = episodes(dtb_seasons[3][1])[1]["Id"]
    assert progress(resumed) == prior_progress[old_resume] and progress(watched) == prior_progress[old_watched]

    guide = app.call(f"/RyokanCompanion/Guide/{dtb}")
    assert [section["title"] for section in guide["storylines"]] == ["Main story", "Side stories and recaps"]
    assert guide["storylines"][0]["releases"][1]["format"] == "OVA"
    assert guide["storylines"][1]["releases"][0]["itemId"] is None
    assert uuid.UUID(guide["playback"]["next"]["itemId"]) == uuid.UUID(resumed)
    assert guide["playback"]["next"]["positionTicks"] == 380000000
    new_password = uuid.uuid4().hex
    second = app.call("/Users/New", "POST", {"Name": "SecondViewer", "Password": new_password})["Id"]
    token = app.call("/Users/AuthenticateByName", "POST", {"Username": "SecondViewer", "Pw": new_password}, token="")["AccessToken"]
    def next_for_second(series):
        return app.call(f"/RyokanCompanion/Guide/{series}", token=token)["playback"]["next"]
    def mark(item):
        app.call(f"/UserPlayedItems/{item}?userId={second}", "POST", token=token)
    regular = episodes(dtb_seasons[1][1])[1]["Id"]
    assert uuid.UUID(next_for_second(dtb)["itemId"]) == uuid.UUID(regular)
    mark(regular)
    for number in range(1, 5):
        current_ova = episodes(dtb_seasons[2][1])[number]["Id"]
        assert uuid.UUID(next_for_second(dtb)["itemId"]) == uuid.UUID(current_ova)
        mark(current_ova)
    assert uuid.UUID(next_for_second(dtb)["itemId"]) == uuid.UUID(watched)
    other_guide = app.call(f"/RyokanCompanion/Guide/{after['Demon Slayer']}", token=token)
    endings = other_guide["optionalBranches"][0]["releases"]
    assert uuid.UUID(endings[0]["itemId"]) == uuid.UUID(special_episode["Id"]) and endings[1]["itemId"] is None
    mark(episodes(demon_seasons[1][1])[1]["Id"])
    missing = next_for_second(after["Demon Slayer"])
    assert missing["itemId"] is None and missing["episode"] == 2 and missing["hold"]
    app.call(f"/RyokanCompanion/Guide/{after['Demon Slayer']}/Play", "POST", expected=409, token=token)
    stock = app.call(f"/Shows/NextUp?userId={second}&seriesId={after['Demon Slayer']}&limit=1", token=token)["Items"]
    print("Stock Next Up with a missing required episode:", [(s["Name"], s["ParentIndexNumber"], s["IndexNumber"]) for s in stock],
          "; the guide stopped at the gap.", flush=True)
    print("Verified four story OVAs in order, exact attached special identity, per-viewer resume and a required episode gap.", flush=True)
    saved_guide = app.call(f"/RyokanCompanion/Guide/{pilot}")
    assert saved_guide["routeLabel"] == catalog["franchises"][0]["routeLabel"]
    assert [r["releaseId"] for r in saved_guide["route"]] == [r["aniListId"] for r in catalog["franchises"][0]["route"]]
    print("Verified a scoped batch, rejection of a stale or conflicting preview, and activation of the remaining franchise.", flush=True)
    print("Verified multiple native franchises, film and OVA labels, pilot progress, and a held ambiguous group.", flush=True)

    def add_episode(release, number):
        title = release["alias"]
        directory = f"/media/{title}/Season 01"
        docker("exec", container, "ln", f"{directory}/{title} S01E01.mp4", f"{directory}/{title} S01E{number:02d}.mp4")

    originals = root / "media/Darker than Black/Season 01"
    example = next(originals.glob("*.mp4"))
    add_episode(darker[0], 2)
    add_episode(demon[0], 2)
    bonus_path = root / "media" / bonus["alias"] / "Season 01"
    bonus_path.mkdir(parents=True)
    os.link(example, bonus_path / "Darker than Black Bonus S01E01.mp4")
    (bonus_path.parent / "tvshow.nfo").write_text(
        '<tvshow><title>Darker than Black: Bonus</title><uniqueid type="AniList">4182</uniqueid></tvshow>'
    )
    catalog["franchises"][1]["releaseOrder"] = [4182, 2025, 7338, 6573]
    write_catalog()
    app.run_task("RefreshLibrary")
    visible = app.items("Series", Fields="Path")
    source = next((item for item in visible if item["Path"] == "/media/Darker than Black"), None)
    assert source is not None, [(item["Name"], item["Path"]) for item in visible]
    new_watched = episodes(source["Id"])[2]["Id"]
    app.call(f"/UserPlayedItems/{new_watched}?userId={user}", "POST")
    watched_before_append = progress(new_watched)
    first = episodes(dtb_seasons[1][1])[1]["Id"]

    app.run_task(PREPARE)
    plan = json.loads((preview / "plan.json").read_text())
    (gate / "trace-enabled").touch()

    def import_after_originals_retire(_):
        assert not app.items("Episode", Ids=new_watched)
        add_episode(darker[0], 3)
        (gate / "release").touch()

    result = during_scan(import_after_originals_retire)
    assert result["Status"] == "Completed", result
    trace = [json.loads(line) for line in docker("exec", container, "cat", "/config/cutover-test/trace").splitlines()]
    (gate / "trace-enabled").unlink()
    commit = next(index for index, state in enumerate(trace) if state["revision"] == plan["id"])

    def video_count(state, title):
        layout = next(group["layout"] for group in state["groups"] if group["layout"]["title"] == title)
        return sum(len(season["videos"]) for season in layout["seasons"])

    assert all(video_count(state, "Demon Slayer") == 4 for state in trace[commit:])
    assert any(video_count(state, "Darker than Black") == initial_dtb_count for state in trace[commit + 1:])
    assert video_count(trace[-1], "Darker than Black") == initial_dtb_count + 3 and trace[-1]["revision"] != plan["id"]
    appended = seasons(dtb)
    assert {index: appended[index] for index in dtb_seasons} == dtb_seasons
    assert appended[4][0] == "Darker than Black: Bonus (Special)"
    eps = episodes(dtb_seasons[1][1])
    assert set(eps) == {1, 2, 3} and eps[1]["Id"] == first and progress(eps[2]["Id"]) == watched_before_append
    assert app.call(userdata(resumed))["PlaybackPositionTicks"] == 380000000
    assert {item["Name"]: item["Id"] for item in app.items("Series")} == after
    assert seasons(after["Demon Slayer"]) == demon_seasons
    assert progress(special_episode["Id"]) == special_progress
    print("Verified a late import retries only its franchise, restores its watched record, and keeps the other franchise active.", flush=True)

    add_episode(darker[0], 4)
    app.run_task("RefreshLibrary")
    app.run_task(PREPARE)
    plan = json.loads((preview / "plan.json").read_text())

    def import_during_first_scan(_):
        add_episode(darker[0], 5)
        (gate / "release").touch()

    result = during_scan(import_during_first_scan, before_publish=True)
    assert result["Status"] == "Completed", result
    final_episodes = episodes(dtb_seasons[1][1])
    assert set(final_episodes) == {1, 2, 3, 4, 5}
    assert all(final_episodes[number]["Id"] == item["Id"] for number, item in eps.items())
    assert progress(final_episodes[2]["Id"]) == watched_before_append
    print("Verified a new episode during the first scan is included in the one fresh retry.", flush=True)

    docker("restart", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    app.run_task("RefreshLibrary")
    assert {item["Name"]: item["Id"] for item in app.items("Series")} == after
    assert app.call(userdata(eps[2]["Id"]))["Played"] and app.call(userdata(resumed))["PlaybackPositionTicks"] == 380000000
    print("Verified the library groups and saved progress after a server restart.", flush=True)

    # A normal import requests a Jellyfin scan but does not change the franchise catalog.
    new_movie = release(500001, "Unrelated Anime Movie", "movie", "sequel", 500000)
    catalog["franchises"].append(group(500000, "Newly eligible franchise",
        [{"title": "Story sequence", "releases": [*unrelated, new_movie]}]))
    write_catalog()
    original_single = episodes(original["Unrelated Anime"])[1]["Id"]
    app.call(userdata(original_single), "POST", {"Played": False, "PlaybackPositionTicks": 210000000})
    single_progress = progress(original_single)
    config = app.call(config_path)
    app.call(config_path, "POST", dict(config, EnableAutomaticUpdates=True), 204)
    catalog_before = (root / "media/.ryokan-franchises.json").read_bytes()
    stable = {episode["Id"]: progress(episode["Id"]) for episode in final_episodes.values()}
    stable[resumed] = progress(resumed)
    add_episode(darker[0], 6)
    app.run_task("RefreshLibrary")

    def automatic_import():
        matches = [episode for episode in app.items("Episode", ParentId=dtb_seasons[1][1])
                   if episode["IndexNumber"] == 6]
        visible = app.items("Series", Fields="Path")
        return matches[0] if (len(matches) == 1 and all(item["Path"] != "/media/Darker than Black" for item in visible)
                              and not (preview / "plan.json").exists()) else None

    unattended = wait_for(automatic_import, seconds=150)
    assert (root / "media/.ryokan-franchises.json").read_bytes() == catalog_before
    assert seasons(dtb) == appended
    assert all(progress(item_id) == saved for item_id, saved in stable.items())
    assert stable[resumed]["PlaybackPositionTicks"] > 0 and stable[eps[2]["Id"]]["Played"]
    expected_ids = {item["Id"] for item in final_episodes.values()} | {unattended["Id"]}
    assert {item["Id"] for item in app.items("Episode", ParentId=dtb_seasons[1][1])} == expected_ids
    revision = json.loads(registry.read_text())["revision"]
    app.run_task("RefreshLibrary")
    time.sleep(7)
    assert json.loads(registry.read_text())["revision"] == revision
    assert automatic_import()["Id"] == unattended["Id"]
    print("Verified an unattended import after an ordinary scan, unchanged catalog, exactly one grouped episode,"
          " stable IDs, watched state, resume position and an idempotent repeat.", flush=True)

    # Offline arrivals exercise catch-up without an operator starting any scan.
    # Limit the first pass to one franchise, as for a live pilot.
    config = app.call(config_path)
    app.call(config_path, "POST", dict(config, AutomaticFranchiseIds=scope), 204)
    docker("stop", container)
    os.link(example, originals / "Darker than Black S01E07.mp4")
    direct = special.with_name("Second bonus S00E02.mp4")
    os.link(special, direct)
    direct.with_suffix(".nfo").write_text('<episodedetails><title>Second bonus</title><season>0</season><episode>2</episode>'
                                         '<uniqueid type="AniList">580003</uniqueid></episodedetails>')
    os.link(special, special.with_name("Third bonus S00E03.mp4"))
    sequel_dir = root / "media" / new_movie["alias"]
    (sequel_dir / "Season 01").mkdir(parents=True)
    (sequel_dir / "tvshow.nfo").write_text(
        '<tvshow><title>Unrelated Anime Movie</title><uniqueid type="AniList">500001</uniqueid></tvshow>')
    os.link(example, sequel_dir / "Season 01" / "Unrelated Anime Movie S01E01.mp4")
    docker("start", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")

    def indexed_once(parent, number):
        matches = [row for row in app.items("Episode", ParentId=parent) if row["IndexNumber"] == number]
        return len(matches) == 1 and not (preview / "plan.json").exists()

    wait_for(lambda: indexed_once(dtb_seasons[1][1], 7), seconds=150)
    assert not indexed_once(demon_seasons[2][1], 2)
    assert all(item["Name"] != "Newly eligible franchise" for item in app.items("Series"))
    assert all(progress(item_id) == saved for item_id, saved in stable.items())
    app.call(config_path, "POST", config, 204)
    app.run_task("RefreshLibrary")
    wait_for(lambda: indexed_once(demon_seasons[2][1], 2), seconds=150)
    branches = app.call(f"/RyokanCompanion/Guide/{after['Demon Slayer']}")["optionalBranches"]
    assert uuid.UUID(branches[0]["releases"][2]["itemId"]) == uuid.UUID(episodes(demon_seasons[2][1])[2]["Id"])
    extra, = next(b["releases"] for b in branches if b["title"] == "Additional specials")
    assert uuid.UUID(extra["itemId"]) == uuid.UUID(episodes(demon_seasons[2][1])[3]["Id"]) and extra["note"] == "Watch position unknown."
    assert progress(special_episode["Id"]) == special_progress
    new_group, = [item for item in app.items("Series") if item["Name"] == "Newly eligible franchise"]
    new_seasons = seasons(new_group["Id"])
    assert len(new_seasons) == 2 and new_seasons[2][0] == "Unrelated Anime Movie (Movie)"
    assert progress(episodes(new_seasons[1][1])[1]["Id"]) == single_progress
    assert not {unrelated[0]["title"], new_movie["title"]}.intersection(item["Name"] for item in app.items("Series"))
    assert (root / "media/.ryokan-franchises.json").read_bytes() == catalog_before
    print("Verified scoped startup catch-up, an attached special and automatic grouping after a second release,"
          " with saved playback state.", flush=True)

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
