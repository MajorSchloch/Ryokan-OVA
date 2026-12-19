"""Exercise an incomplete route and an intact native queue with disposable viewing histories."""
import json
import os
from pathlib import Path
import subprocess
import uuid

from library import ACTIVATE, PREPARE, group, release
from verify import GUID, Jellyfin, main, wait_for, write_media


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
    guides = [guide("Lights", first, route), guide("Coast", incomplete, [incomplete, finale]),
              guide("River", aligned[0], aligned)]
    media = root / "media"
    available = [first, second, incomplete, finale, *aligned]
    write_media(root, container, available)
    for part in available:
        video, = (media / part["alias"]).glob("Season 01/*.mp4")
        for number in range(2, part["episodes"] + 1):
            if part is incomplete and number == 2:
                continue
            os.link(video, video.with_name(video.name.replace("E01", f"E{number:02}")))
    (media / ".ryokan-franchises.json").write_text(json.dumps({"schemaVersion": 1, "franchises": guides}))
    config = f"/Plugins/{GUID}/Configuration"
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=False), 204)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []} for k in ("Series", "Season", "Episode")]}}, 204)
    app.run_task("RefreshLibrary")
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    shows = {s["Name"]: s["Id"] for s in app.items("Series")}
    assert set(shows) == {"Lights", "Coast", "River"}, list(shows)

    def episodes(sid):
        return {(e["ParentIndexNumber"], e["IndexNumber"]): e["Id"] for e in app.items("Episode", ParentId=sid)}

    def watch(sid, client=viewer):
        return client.call(f"/RyokanCompanion/Guide/{sid}")

    def played(item):
        viewer.call(f"/UserPlayedItems/{item}?userId={user}", "POST")

    def check_next(sid, expected):
        for query in ("", f"&seriesId={sid}"):
            rows = viewer.call(f"/Shows/NextUp?userId={user}&limit=100" + query)["Items"]
            assert [r["Id"] for r in rows if r.get("SeriesId") == sid] == ([expected] if expected else [])
        step = watch(sid)["playback"]["next"]
        assert (step["itemId"].replace("-", "") if step else None) == expected

    def queue(sid, query="sortBy=SortName&isMissing=false"):
        result = viewer.call(f"/Shows/{sid}/Episodes?userId={user}&limit=150&" + query)
        return [r["Id"] for r in result["Items"]]

    sid = shows["Lights"]
    files = episodes(sid)
    assert queue(sid) == [files[k] for k in sorted(files)]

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
    played(files[1, 2])
    gap(viewer, bridge, "movie", files[2, 1])
    if args.playwright:
        subprocess.run(["node", str(Path(__file__).with_name("optional_browser.cjs"))], check=True, text=True,
                       input=json.dumps(dict(base=base, series=sid, password=password, gap=files[2, 1],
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


if __name__ == "__main__":
    main(run, install_current=True)
