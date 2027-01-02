"""Exercise the window between publication and post-scan maintenance with generated media."""
import json
import os
import time
import uuid
from urllib.request import Request, urlopen

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, Jellyfin, docker, fixture_url, main, wait_for, write_media


def run(args, root, container, base):
    assert args.scan_gate
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy", 240)
    first = app.setup("FixtureAdmin", uuid.uuid4().hex)
    password = uuid.uuid4().hex
    second = app.call("/Users/New", "POST", {"Name": "Viewer", "Password": password})["Id"]
    viewer = Jellyfin(base, "ViewerFixture").call("/Users/AuthenticateByName", "POST",
                                                 {"Username": "Viewer", "Pw": password})["AccessToken"]
    app.call("/Auth/Keys?app=RyokanFixture", "POST", expected=204)
    key, = [x["AccessToken"] for x in app.call("/Auth/Keys")["Items"] if x["AppName"] == "RyokanFixture"]
    story = release(931001, "Autumn")
    sequel = release(931002, "Winter", "tv", "sequel", story["aniListId"])
    parts = [story, sequel]
    guide = group(story["aniListId"], "Seasons", [{"title": "Releases", "releases": parts}], parts)
    write_media(root, container, parts)
    media = root / "media"
    source = media / sequel["alias"]
    original, = (source / "Season 01").glob("*.mp4")
    native = root / "config/plugins" / ASSEMBLY / "native-franchise"
    registry = native / "library-groups.json"
    cursors = native / "maintenance-cursors.json"
    catalog = media / ".ryokan-franchises.json"
    gate = root / "config/cutover-test"
    gate.mkdir()

    def publish(revision, *events):
        temp = catalog.with_suffix(".tmp")
        temp.write_text(json.dumps({"schemaVersion": 1, "franchises": [guide],
                                    "retirementRevision": revision, "retirements": events}))
        temp.replace(catalog)

    def receipt(revision, old, target=None):
        event = dict(id=revision, alias=source.name, sourceProviderId=sequel["sourceProviderId"],
                     paths=[old.relative_to(source).as_posix()])
        if target:
            event.update(replacement=target.relative_to(source).as_posix(), replacementBytes=target.stat().st_size)
        return event

    def automatic(enabled):
        url = f"/Plugins/{GUID}/Configuration"
        app.call(url, "POST", dict(app.call(url), EnableAutomaticUpdates=enabled), 204)

    def progress(user):
        values = app.call(f"/UserItems/{item}/UserData?userId={user}")
        return {k: values.get(k) for k in ("Played", "PlaybackPositionTicks", "IsFavorite", "PlayCount", "LastPlayedDate")}

    def linked(target):
        return os.readlink(link) == "/" + target.relative_to(root).as_posix()

    def verify(target, final=False, subtitle=".en.srt"):
        assert linked(target), "The generated path still points at the retired source"
        assert os.readlink(link.with_suffix(subtitle)) == "/" + target.with_suffix(subtitle).relative_to(root).as_posix()
        episodes = app.items("Episode", ParentId=series)
        assert [x["Id"] for x in episodes if x["ParentIndexNumber"] == 2 and x["IndexNumber"] == 1] == [item]
        if final:
            assert len(app.items("Episode")) == len(episodes) == 2
        assert [progress(u) for u in (first, second)] == saved
        request = Request(f"{app.base}/Videos/{item}/stream?static=true",
                          headers={"Authorization": f'MediaBrowser Token="{app.token}"', "Range": "bytes=0-16383"})
        with urlopen(request) as response:
            assert response.status == 206 and response.read() == target.read_bytes()[:16384]

    def settled(revision):
        if not cursors.exists() or (native / "maintenance-pending.json").exists():
            return False
        cursor, = json.loads(cursors.read_text()).values()
        return cursor["revision"] == revision and not app.call("/RyokanCompanion/Health")["issues"]

    def arm():
        for name in ("entered", "release", "finished"):
            (gate / name).unlink(missing_ok=True)
        (gate / "arm").write_text(json.loads(registry.read_text())["revision"])

    def pause_scan():
        app.call("/Library/Refresh", "POST", expected=204)
        wait_for(lambda: (gate / "entered").exists())

    def metadata(path, number=1, provider=931002):
        path.with_suffix(".nfo").write_text(
            '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>\n'
            f'<!-- Ryokan episode title {provider} {number} -->\n'
            f'<episodedetails><title>Winter day</title><season>1</season><episode>{number}</episode></episodedetails>')

    metadata(original)
    publish(0)
    automatic(False)
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    for task in ("RefreshLibrary", PREPARE, ACTIVATE):
        app.run_task(task)
    series, = [s["Id"] for s in app.items("Series")]
    item, = [e["Id"] for e in app.items("Episode", ParentId=series) if e["ParentIndexNumber"] == 2]
    layout = json.loads(registry.read_text())["groups"][0]["layout"]
    link = root / layout["seriesPath"].lstrip("/") / "Season 02/S02E01.mp4"
    app.call(f"/UserPlayedItems/{item}?userId={first}", "POST")
    app.call(f"/UserItems/{item}/UserData?userId={second}", "POST",
             {"PlaybackPositionTicks": 370000000, "IsFavorite": True, "PlayCount": 2,
              "LastPlayedDate": "2025-01-01T00:00:00Z"})
    saved = [progress(u) for u in (first, second)]
    assert saved[0]["Played"] and saved[0]["PlayCount"] and saved[0]["LastPlayedDate"]
    assert saved[1]["PlaybackPositionTicks"] == 370000000 and saved[1]["IsFavorite"]
    assert saved[1]["PlayCount"] == 2 and saved[1]["LastPlayedDate"]
    automatic(True)
    app.run_task("RefreshLibrary")
    wait_for(lambda: settled(0))
    verify(original, True)

    # Keep a staged video with a different release filename beside the original.
    # The scan has enumerated the library but cannot finish until we release it.
    arm()
    try:
        pause_scan()
        staged = original.with_name(f".ryokan-{uuid.uuid4().hex}.mp4.ryokan-new")
        docker("exec", container, "/usr/lib/jellyfin-ffmpeg/ffmpeg", "-hide_banner", "-loglevel", "error",
               "-f", "lavfi", "-i", "color=c=green:s=320x180:r=8:d=600", "-c:v", "libx264", "-preset", "ultrafast",
               "-pix_fmt", "yuv420p", "-f", "mp4", "/" + staged.relative_to(root).as_posix())
        old_bytes, new_bytes = original.read_bytes(), staged.read_bytes()
        assert old_bytes[:16384] != new_bytes[:16384]
        inode = link.lstat().st_ino
        before = registry.read_bytes(), cursors.read_bytes()
        endpoint = "/RyokanCompanion/Replacement"
        request = dict(alias=source.name, sourceProviderId=sequel["sourceProviderId"], episode=1,
                       previous=original.relative_to(source).as_posix(), staged=staged.relative_to(source).as_posix(),
                       previousBytes=len(old_bytes), stagedBytes=len(new_bytes), nonce=uuid.uuid4().hex)

        def decline(**changes):
            app.call(endpoint, "POST", dict(request, **changes), expected=409, token=key, raw=True)

        for token, status in (("", 401), (viewer, 403), (app.token, 403)):
            app.call(endpoint, "POST", request, expected=status, token=token, raw=True)
        outside = dict(request, alias="Outside", sourceProviderId=932000, nonce=uuid.uuid4().hex)
        assert app.call(endpoint, "POST", outside, token=key) == {"nonce": outside["nonce"], "status": "unmanaged"}
        # A player on the same series holds the handoff even if the
        # replacement itself is ready. Another episode keeps the saved
        # progress on the fixture episode independent of this session.
        other, = [e["Id"] for e in app.items("Episode", ParentId=series) if e["Id"] != item]
        session = {"ItemId": other, "PlaySessionId": uuid.uuid4().hex, "PositionTicks": 0}
        app.call("/Sessions/Playing", "POST", session, 204)
        try:
            decline()
            verify(original)
        finally:
            app.call("/Sessions/Playing/Stopped", "POST", session, 204)
        decline(alias="Outside")
        decline(previousBytes=len(old_bytes) + 1)
        decline(stagedBytes=len(new_bytes) + 1)
        decline(episode=2)
        decline(sourceProviderId=story["sourceProviderId"])
        decline(staged=request["previous"])
        decline(staged="Season 01/../Season 01/" + staged.name)
        # A readable link to the wrong file must fail readiness before
        # Companion takes a snapshot or touches the viewer data.
        # Change the link inside Docker so both readers see the same mount.
        grouped_path = "/" + link.relative_to(root).as_posix()
        other_path = "/" + staged.relative_to(root).as_posix()
        docker("exec", container, "mv", grouped_path, grouped_path + ".held")
        try:
            docker("exec", container, "ln", "-s", other_path, grouped_path)
            assert docker("exec", container, "readlink", grouped_path) == other_path
            decline()
            assert not list(native.glob("track-choice-*.json"))
        finally:
            docker("exec", container, "mv", "-fT", grouped_path + ".held", grouped_path)
        decline(nonce="invalid")
        decline(staged="Season 01/.bad.txt.ryokan-new")
        ambiguous = original.with_name("Winter alternate S01E01.mp4")
        os.link(staged, ambiguous)
        decline()
        ambiguous.unlink()
        verify(original)

        # A dropped response cannot retire the old path or change the grouped
        # link. Retry the same request, then confirm a fresh operation nonce.
        app.call(endpoint, "POST", request, token=key)
        for nonce in (request["nonce"], uuid.uuid4().hex):
            result = app.call(endpoint, "POST", dict(request, nonce=nonce), token=key)
            assert result == {"nonce": nonce, "status": "ready"}
            assert before == (registry.read_bytes(), cursors.read_bytes())
            assert original.read_bytes() == old_bytes and staged.read_bytes() == new_bytes
            assert link.lstat().st_ino == inode
            verify(original)

        # A competing stage may not discard an outstanding receipt,
        # even when this episode has history but no remembered tracks.
        current, = native.glob("track-choice-*.json")
        snapshot = current.read_bytes()
        competing = staged.with_name(".competing.mp4.ryokan-new")
        os.link(staged, competing)
        try:
            decline(staged=competing.relative_to(source).as_posix())
            assert current.read_bytes() == snapshot
        finally:
            competing.unlink()
        assert not app.call("/RyokanCompanion/Health")["replacementChecks"]
        staged.replace(original)
        assert original.read_bytes() == new_bytes and link.lstat().st_ino == inode
        verify(original)
        decline()  # A consumed staging file cannot authorize another swap.
        original.with_suffix(".en.srt").rename(root / "retained.srt")
        original.with_suffix(".en.ass").write_text(
            "[Script Info]\nScriptType: v4.00+\n\n[Events]\n"
            "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
            "Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Improved dialogue\n")
        custom = link.with_suffix(".ja.srt")
        custom.write_text("1\n00:00:00,000 --> 00:00:02,000\nCustom subtitle\n")
        original.with_suffix(".ja.srt").write_bytes((root / "retained.srt").read_bytes())
        publish(0)
    finally:
        (gate / "release").touch()
    wait_for(lambda: (gate / "finished").exists())
    wait_for(lambda: all(t["State"] == "Idle" for t in app.call("/ScheduledTasks") if t["Key"] == "RefreshLibrary"))
    # Sidecar publication can precede the same-size video's timestamp
    # refresh. Wait for the actual verification in the same scan deadline.
    def verified_handoff():
        if (settled(0) and link.with_suffix(".en.ass").is_symlink()
                and not os.path.lexists(link.with_suffix(".en.srt"))):
            return app.call("/RyokanCompanion/Health")["replacementChecks"]

    try:
        checks = wait_for(verified_handoff, 150)
    except AssertionError as error:
        health = app.call("/RyokanCompanion/Health")
        raise AssertionError((health["status"], health["issues"], health["replacementChecks"],
                              {"receiptPending": current.exists()})) from error
    verify(original, True, ".en.ass")
    check, = checks
    assert check["sameItem"] and check["history"] == check["resume"] == "Kept", check
    assert check["audio"] == check["subtitles"] == "None", check
    assert not custom.is_symlink() and "Custom subtitle" in custom.read_text()
    custom.unlink()
    original.with_suffix(".ja.srt").unlink()
    (root / "retained.srt").rename(original.with_suffix(".en.srt"))
    original.with_suffix(".en.ass").unlink()
    publish(0)
    wait_for(lambda: link.with_suffix(".en.srt").is_symlink() and not os.path.lexists(link.with_suffix(".en.ass")))
    verify(original, True)
    assert before == (registry.read_bytes(), cursors.read_bytes())
    assert link.lstat().st_ino == inode
    print("Readiness retries left the original playable until atomic replacement during a slow scan.", flush=True)

    # Real publication order: retire the old filename, install the new one and
    # its sidecar, atomically publish the receipt, then request the scan.
    new = original.with_name("Winter restored S01E01.mp4")
    docker("exec", container, "/usr/lib/jellyfin-ffmpeg/ffmpeg", "-hide_banner", "-loglevel", "error",
           "-f", "lavfi", "-i", "color=c=red:s=320x180:r=8:d=600", "-c:v", "libx264", "-preset", "ultrafast",
           "-pix_fmt", "yuv420p", "/cache/next.mp4")
    assert original.read_bytes()[:16384] != (root / "cache/next.mp4").read_bytes()[:16384]
    # Miss the filesystem notification deliberately. Enabling just before
    # RefreshLibrary isolates the scan-start fallback from the catalog watcher.
    automatic(False)
    arm()
    original.rename(root / "retained.mp4")
    (root / "cache/next.mp4").rename(new)
    original.with_suffix(".en.srt").rename(new.with_suffix(".en.srt"))
    metadata(new)
    upgrade = receipt(1, original, new)
    publish(1, upgrade)
    time.sleep(.5)
    assert linked(original)
    automatic(True)
    try:
        pause_scan()
        assert any(e["Id"] == item for e in app.items("Episode", ParentId=series)), "Pruned inside scan"
        inode = link.lstat().st_ino
        for _ in range(4):
            publish(1, upgrade)
            verify(new)
            time.sleep(.25)
            assert link.lstat().st_ino == inode
    finally:
        (gate / "release").touch()
    wait_for(lambda: settled(1), 120)
    verify(new, True)
    assert link.lstat().st_ino == inode
    print("Verified the same playable grouped episode during a slow scan and after repeated events.", flush=True)

    # This time the scan is already past enumeration. No second scan-start
    # notification will arrive before we check the new target.
    arm()
    renamed = new.with_name("Winter renamed S01E01.mp4")
    try:
        pause_scan()
        verify(new)
        before = registry.read_bytes(), cursors.read_bytes()
        new.rename(renamed)
        new.with_suffix(".en.srt").rename(renamed.with_suffix(".en.srt"))
        new.with_suffix(".nfo").rename(renamed.with_suffix(".nfo"))
        change = receipt(2, new, renamed)
        # Half-published rename, conflicting identity and wrong slot. A
        # plausible filename or byte count cannot make any of these safe.
        for bad in (dict(change, replacementBytes=1), dict(change, sourceProviderId=story["sourceProviderId"])):
            publish(2, bad)
            time.sleep(.5)
            assert linked(new)
        for n, provider in ((2, 931002), (1, 931001)):
            metadata(renamed, n, provider)
            publish(2, change)
            time.sleep(.5)
            assert linked(new)
        # A placeholder NFO with no title marker still proves the local
        # episode number when the release NFO proves the provider identity.
        renamed.with_suffix(".nfo").write_text(
            "<episodedetails><title>Episode 1</title><season>1</season><episode>1</episode></episodedetails>")
        publish(2, change)
        wait_for(lambda: linked(renamed), 10)
        verify(renamed)
        assert before == (registry.read_bytes(), cursors.read_bytes())
        # Simulate a process exit after the atomic rename, before the
        # post-scan worker has committed a registration or written a cursor.
        docker("kill", container)
    finally:
        (gate / "release").touch()
    docker("start", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy", 240)
    wait_for(lambda: settled(2), 120)
    verify(renamed, True)
    print("A mid-scan rename survived restart before registration and kept both playback records.", flush=True)

    def held():
        return any(i["kind"] == "Mapping" and i["review"] for i in app.call("/RyokanCompanion/Health")["issues"])

    # An indexed match may not override a contradictory Ryokan marker.
    before = registry.read_bytes(), cursors.read_bytes()
    a = renamed.with_name("Winter A S01E01.mp4")
    renamed.rename(a)
    metadata(a, provider=931001)
    publish(3, receipt(3, renamed, a))
    app.run_task("RefreshLibrary")
    wait_for(held)
    assert before == (registry.read_bytes(), cursors.read_bytes()) and linked(renamed)
    a.rename(renamed)
    publish(3)
    app.run_task("RefreshLibrary")
    wait_for(lambda: settled(3))
    verify(renamed, True)

    # Both files could fit. Even a matching NFO is insufficient if Ryokan
    # publishes competing receipts. Do not repair or retire the slot by guess.
    before = registry.read_bytes(), cursors.read_bytes()
    b = renamed.with_name("Winter B S01E01.mp4")
    renamed.rename(a)
    os.link(a, b)
    metadata(a)
    metadata(b)
    publish(5, receipt(4, renamed, a), receipt(5, renamed, b))
    app.run_task("RefreshLibrary")
    wait_for(held)
    assert before == (registry.read_bytes(), cursors.read_bytes()) and linked(renamed)
    a.rename(renamed)
    b.unlink()
    publish(5)
    app.run_task("RefreshLibrary")
    wait_for(lambda: settled(5))
    verify(renamed, True)
    print("Competing claims were held for mapping review, then cleared on restoration.", flush=True)

    retained, = [e["Id"] for e in app.items("Episode", ParentId=series) if e["ParentIndexNumber"] == 1]
    renamed.rename(root / "removed.mp4")
    publish(6, receipt(6, renamed))
    app.run_task("RefreshLibrary")
    wait_for(lambda: settled(6) and not os.path.lexists(link), 120)
    assert [e["Id"] for e in app.items("Episode")] == [retained]
    print("Confirmed deletion removed just the retired episode.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
