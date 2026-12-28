"""Verify the player counter against actual grouped and standalone Jellyfin episodes."""
import json
import os
from pathlib import Path
import subprocess
import time
import uuid

from library import ACTIVATE, PREPARE, group, release
from verify import Jellyfin, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    password = uuid.uuid4().hex
    app.setup("CounterViewer", password)
    show = release(981001, "Northern Lights")
    combined = release(20918, "Voyage", "ona", "sequel", 981001)
    film = release(981002, "Afterglow", "movie", "sequel", 20918)
    show["episodes"], combined["episodes"], film["episodes"] = 12, 4, 1
    parts = [show, combined, film]
    standalone = release(981003, "Harbor")
    media = root / "media"
    write_media(root, container, parts + [standalone])
    for part, count in [(show, 12), (standalone, 4)]:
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
    guide = group(981001, show["title"], [{"title": "Main", "releases": parts}], parts)
    (media / ".ryokan-franchises.json").write_text(json.dumps({
        "schemaVersion": 1, "retirementRevision": 0, "retirements": [], "franchises": [guide]}))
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

    assert counter(files[1, 5]) == dict(first=5, last=5, total=12, remaining=7, nextGap=None)
    assert counter(files[1, 12])["remaining"] == 0
    assert counter(files[2, 1]) == dict(first=1, last=2, total=4, remaining=2, nextGap=None)
    counter(files[3, 1], 204)
    app.call(f"/RyokanCompanion/Counter/{files[1, 5]}", token="", expected=401)
    counter(series["Northern Lights"], 204)
    counter(uuid.uuid4().hex, 204)
    harbor = {e["IndexNumber"]: e["Id"] for e in app.items("Episode", ParentId=series["Harbor"])}
    counter(harbor[1], 204)

    def publish(total=None, provider=981003, age=0, duplicate=False):
        hint = dict(sourceProviderId=provider, alias="Harbor", total=total)
        tmp = media / "counter.tmp"
        tmp.write_text(json.dumps({"schemaVersion": 1, "kind": "ryokan-availability",
                                   "generatedAt": int(time.time()) - age, "releases": [
                                       dict(sourceProviderId=981003, alias="Harbor", episodes={"2": "pending"})],
                                   "seasons": [hint, hint] if duplicate else [hint]}))
        tmp.replace(media / ".ryokan-availability.json")

    for bad in [dict(total=3), dict(provider=981001), dict(age=600), dict(duplicate=True)]:
        publish(**bad)
        counter(harbor[1], 204)
    publish(12)
    assert counter(harbor[1])["remaining"] == 11
    secret = uuid.uuid4().hex
    denied = app.call("/Users/New", "POST", {"Name": "Restricted", "Password": secret})
    app.call(f"/Users/{denied['Id']}/Policy", "POST", dict(denied["Policy"], BlockedTags=["restricted"]), 204)
    restricted = Jellyfin(base)
    restricted.token = restricted.call("/Users/AuthenticateByName", "POST",
                                       {"Username": "Restricted", "Pw": secret})["AccessToken"]
    first = f"/RyokanCompanion/Counter/{harbor[1]}"
    assert restricted.call(first)["nextGap"] is None
    publish()
    restricted.call(first, expected=204)
    assert counter(harbor[1]) == dict(first=1, last=1, total=None, remaining=3, nextGap=None)
    counter(harbor[4], 204)
    print("Verified season counts, combined episodes, unknown totals, movies and inconsistent metadata.", flush=True)

    if args.playwright:
        subprocess.run(["node", str(Path(__file__).with_name("episode_counter_browser.cjs"))], check=True, text=True,
                       input=json.dumps(dict(base=base, password=password, item=files[1, 5], partial=harbor[1],
                                             playwright=str(args.playwright.resolve()),
                                             output=str(args.output.resolve()) if args.output else None)))


if __name__ == "__main__":
    main(run, install_current=True)
