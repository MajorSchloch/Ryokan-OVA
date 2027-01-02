"""Check the tracks Jellyfin offers after a grouped episode changes in place."""
import hashlib
import json
import shutil
import subprocess
import uuid

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, ROOT, Jellyfin, docker, fixture_url, main, wait_for, write_media


def run(args, root, container, base):
    admin = Jellyfin(base)
    wait_for(lambda: admin.call("/health", raw=True) == "Healthy", 180)
    secret = uuid.uuid4().hex
    first = admin.setup("Fixture", secret)
    admin.call("/Auth/Keys?app=RyokanFixture", "POST", expected=204)
    key, = [x["AccessToken"] for x in admin.call("/Auth/Keys")["Items"] if x["AppName"] == "RyokanFixture"]
    viewers = [(first, admin)]
    for name in ("Viewer", "Default"):
        password = uuid.uuid4().hex
        second = admin.call("/Users/New", "POST", {"Name": name, "Password": password})["Id"]
        client = Jellyfin(base, name)
        client.token = client.call("/Users/AuthenticateByName", "POST", {"Username": name, "Pw": password})["AccessToken"]
        viewers.append((second, client))

    def configure(user, client):
        config = client.call("/Users/Me")["Configuration"]
        config.update(AudioLanguagePreference="eng", SubtitleLanguagePreference="ger",
                      PlayDefaultAudioTrack=False, SubtitleMode="Always",
                      RememberAudioSelections=True, RememberSubtitleSelections=True)
        client.call(f"/Users/{user}/Configuration", "POST", config, 204)

    for viewer in viewers:
        configure(*viewer)
    first_part = release(941001, "Morning")
    sequel = release(941002, "Evening", "tv", "sequel", first_part["aniListId"])
    parts = [first_part, sequel]
    guide = group(first_part["aniListId"], "Day", [{"title": "Releases", "releases": parts}], parts)
    write_media(root, container, parts)
    media = root / "media"
    source = media / sequel["alias"]
    video, = (source / "Season 01").glob("*.mp4")
    template = root / "cache/template.mp4"
    video.rename(template)
    video.with_suffix(".en.srt").rename(root / "cache/fixture.srt")
    video = video.with_suffix(".mkv")
    video.with_suffix(".nfo").write_text(
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>\n'
        '<!-- Ryokan episode title 941002 1 -->\n'
        '<episodedetails><title>Twilight</title><season>1</season><episode>1</episode></episodedetails>')
    catalog = media / ".ryokan-franchises.json"
    registry = root / "config/plugins" / ASSEMBLY / "native-franchise"
    cursor = registry / "maintenance-cursors.json"

    def publish(revision=0, events=()):
        temp = catalog.with_suffix(".tmp")
        temp.write_text(json.dumps({"schemaVersion": 1, "franchises": [guide],
                                    "retirementRevision": revision, "retirements": events}))
        temp.replace(catalog)

    def render(target, audio, subtitles, mp4=False):
        params = []
        for kind, stream, languages in (("a", "1:a", audio), ("s", "2:s", subtitles)):
            for index, language in enumerate(languages):
                params.extend(["-map", stream, f"-metadata:s:{kind}:{index}", f"language={language}"])
        docker("exec", container, "/usr/lib/jellyfin-ffmpeg/ffmpeg", "-hide_banner", "-loglevel", "error",
               "-i", "/cache/template.mp4", "-f", "lavfi", "-t", "600", "-i", "anullsrc=r=8000:cl=mono",
               "-i", "/cache/fixture.srt", "-map", "0:v", *params,
               "-c:v", "copy", "-c:a", "aac", "-c:s", "mov_text" if mp4 else "srt",
               "-f", "mp4" if mp4 else "matroska", "/" + target.relative_to(root).as_posix())

    render(video, ["eng", "jpn"], ["ger", "eng", "spa"])
    publish()
    config_url = f"/Plugins/{GUID}/Configuration"
    admin.call(config_url, "POST", dict(admin.call(config_url), EnableAutomaticUpdates=False), 204)
    admin.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false",
               "POST", {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
               "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                               for k in ("Series", "Season", "Episode")]}}, 204)
    for task in ("RefreshLibrary", PREPARE, ACTIVATE):
        admin.run_task(task)
    item, = [e["Id"] for e in admin.items("Episode") if e["ParentIndexNumber"] == 2]
    admin.call(config_url, "POST", dict(admin.call(config_url), EnableAutomaticUpdates=True), 204)
    admin.run_task("RefreshLibrary")
    wait_for(lambda: cursor.exists() and json.loads(cursor.read_text()))

    def playback(user, client):
        info = client.call(f"/Items/{item}/PlaybackInfo?userId={user}")["MediaSources"][0]
        streams = {s["Index"]: s.get("Language") for s in info["MediaStreams"] if s["Type"] in ("Audio", "Subtitle")}
        chosen = [info.get("Default" + kind + "StreamIndex") for kind in ("Audio", "Subtitle")]
        return streams, chosen, tuple(streams.get(i) for i in chosen)

    def check(selection):
        values = [playback(*v) for v in viewers]
        assert [x[1] for x in values] == selection, values
        return True

    def choose(viewer, audio, sub):
        user, client = viewer
        session = dict(ItemId=item, MediaSourceId=item, PlaySessionId=uuid.uuid4().hex, PositionTicks=370000000,
                       AudioStreamIndex=audio, SubtitleStreamIndex=sub, CanSeek=True, IsPaused=False)
        client.call("/Sessions/Playing", "POST", session, 204)
        client.call("/Sessions/Playing/Progress", "POST", dict(session, EventName="TimeUpdate"), 204)
        client.call("/Sessions/Playing/Stopped", "POST", session, 204)

    def state():
        keys = ("Played", "PlaybackPositionTicks", "PlayCount", "IsFavorite", "LastPlayedDate")
        rows = [client.call(f"/UserItems/{item}/UserData?userId={user}") for user, client in viewers]
        return [{k: row.get(k) for k in keys} for row in rows]

    def restart():
        docker("restart", container)
        for _, client in viewers:
            client.base = fixture_url(container)
        wait_for(lambda: admin.call("/health", raw=True) == "Healthy", 120)

    def health():
        return admin.call("/RyokanCompanion/Health")

    def results():
        checks = health()["replacementChecks"]
        assert all(text not in json.dumps(checks) for text in
                   ("/media/", "/config/", item, "PositionTicks", "StreamIndex", *[v[0] for v in viewers]))
        return checks

    def outcome(audio="Kept", subs="Kept", same=True, history="Kept", count=1):
        def completed():
            values = results()
            return values if len(values) >= count else None
        checks = wait_for(completed)
        assert len(checks) == count, checks
        latest = checks[0]
        assert latest["title"] == "Day" and (latest["season"], latest["episode"]) == (2, 1), latest
        assert latest["sameItem"] == same and latest["history"] == history and latest["resume"] == history, latest
        assert latest["audio"] == audio and latest["subtitles"] == subs, latest
        print("Replacement result", latest, flush=True)

    def consumed():
        return not any(registry.glob("track-choice-*.json*"))

    def stage(audio, subs, ext="mkv", remembered=2):
        staging = video.with_name(f".ryokan-{uuid.uuid4().hex}.{ext}.ryokan-new")
        if audio is None:
            shutil.copy2(video, staging)
        else:
            render(staging, audio, subs, ext == "mp4")
        request = dict(alias=source.name, sourceProviderId=sequel["sourceProviderId"], episode=1,
                       previous=video.relative_to(source).as_posix(), staged=staging.relative_to(source).as_posix(),
                       previousBytes=video.stat().st_size, stagedBytes=staging.stat().st_size, nonce=uuid.uuid4().hex)
        wait_for(lambda: admin.call("/RyokanCompanion/Replacement", "POST", request, token=key)["status"] == "ready", 15)
        receipt, = registry.glob("track-choice-*.json")
        assert receipt.stat().st_mode & 0o777 == 0o600
        rows = json.loads(receipt.read_text())["change"]["viewers"]
        assert sum(r["audio"] is not None or r["subtitle"] is not None for r in rows) == remembered
        assert "playbackPositionTicks" not in receipt.read_text()
        return staging

    # No playback records or remembered tracks. Only the grouped item
    # and replacement file can be verified, even if the server restarts.
    staged = stage(["eng", "jpn"], ["ger", "eng"], remembered=0)
    restart()
    staged.replace(video)
    publish()
    admin.run_task("RefreshLibrary")
    wait_for(consumed)
    outcome("None", "None", history="None")
    empty = results()
    # Discarding an identical staged copy looks like publication unless the
    # original index was also compared. No second success may be reported.
    identical = stage(None, None, remembered=0)
    identical.unlink()
    publish()
    admin.run_task("RefreshLibrary")
    wait_for(consumed)
    assert results() == empty
    check([[1, 3]] * 3)
    choose(viewers[0], 2, 4)
    choose(viewers[1], 1, -1)
    admin.call(f"/UserPlayedItems/{item}?userId={viewers[1][0]}", "POST")
    admin.call(f"/UserFavoriteItems/{item}?userId={first}", "POST")
    # A favorite without track overrides must survive the ID switch too.
    admin.call(f"/UserFavoriteItems/{item}?userId={viewers[2][0]}", "POST")
    saved = state()
    assert saved[0]["PlaybackPositionTicks"] == 370000000 and saved[0]["IsFavorite"]
    assert saved[1]["Played"] and saved[1]["PlayCount"] and saved[1]["LastPlayedDate"]
    assert saved[2]["IsFavorite"]
    original = [[2, 4], [1, -1], [1, 3]]
    check(original)
    user, client = viewers[1]
    disabled = dict(client.call("/Users/Me")["Configuration"],
                    RememberAudioSelections=False, RememberSubtitleSelections=False)
    client.call(f"/Users/{user}/Configuration", "POST", disabled, 204)
    cancelled = stage(["jpn", "eng"], ["eng", "ger"], remembered=1)
    cancelled.unlink()
    admin.run_task("RefreshLibrary")
    wait_for(consumed)
    configure(*viewers[1])
    assert check(original) and state() == saved and results() == empty
    print("A cancelled stage discarded its receipt and respected disabled track memory.", flush=True)

    staged = stage(["jpn", "eng"], ["eng", "ger"])
    # A restart before publication must not consume this choice. Neither
    # an interrupted write nor a corrupt neighbor can spoil the good one.
    receipt, = registry.glob("track-choice-*.json")
    receipt.with_suffix(".json.tmp").write_bytes(b"{")
    corrupt = registry / ("track-choice-" + "0" * 64 + ".json")
    corrupt.write_bytes(b"{")
    restart()
    admin.run_task("RefreshLibrary")
    wait_for(lambda: not corrupt.exists() and not receipt.with_suffix(".json.tmp").exists())
    assert receipt.exists() and state() == saved and not results()
    check(original)
    # A different episode in this group starts after readiness was granted.
    # Do not change any selection while this session is active.
    sibling, = [e["Id"] for e in admin.items("Episode") if e["ParentIndexNumber"] == 1]
    session = {"ItemId": sibling, "PlaySessionId": uuid.uuid4().hex, "PositionTicks": 0}
    admin.call("/Sessions/Playing", "POST", session, 204)
    staged.replace(video)
    publish()
    admin.run_task("RefreshLibrary")
    wait_for(lambda: any(i["kind"] == "Playback" and not i["review"] for i in health()["issues"]))
    assert receipt.exists() and state() == saved and not results()
    admin.call("/Sessions/Playing/Stopped", "POST", session, 204)
    reordered = [[1, 3], [2, -1], [2, 4]]
    wait_for(lambda: check(reordered))
    wait_for(consumed)
    wait_for(lambda: any(c["kind"] == "Tracks" for c in health()["recentChanges"]))
    assert [playback(*v)[2] for v in viewers] == [("jpn", "eng"), ("eng", None), ("eng", "deu")]
    assert state() == saved
    outcome()
    print("Two remembered choices and one profile default survived a restart before publication.", flush=True)

    # A change in container creates a new native ID. The official replacement
    # receipt and Companion's regular playback transfer must finish first.
    old = video
    previous = item
    staged = stage(["eng", "jpn"], ["ger", "eng"], "mp4")
    video = old.with_suffix(".mp4")
    staged.replace(video)
    old.unlink()
    event = dict(id=1, alias=source.name, sourceProviderId=sequel["sourceProviderId"],
                 paths=[old.relative_to(source).as_posix()], replacement=video.relative_to(source).as_posix(),
                 replacementBytes=video.stat().st_size)
    publish(1, [event])
    restart()
    admin.run_task("RefreshLibrary")
    wait_for(lambda: list(json.loads(cursor.read_text()).values())[0]["revision"] == 1
             and not (registry / "maintenance-pending.json").exists(), 120)
    item, = [e["Id"] for e in admin.items("Episode") if e["ParentIndexNumber"] == 2]
    assert item != previous and state() == saved
    wait_for(lambda: check(original))
    wait_for(consumed)
    assert state() == saved
    # The guide must see the same attached progress as the player even
    # after Jellyfin assigns an episode a new ID during the format change.
    series, = admin.items("Series")
    for (_, client), history in zip(viewers, saved):
        page = client.call(f"/RyokanCompanion/Overview/{series['Id']}")["guide"]
        guide_row, = [r for r in page["route"] if r["releaseId"] == sequel["aniListId"]]
        assert guide_row["watched"] == history["Played"]
        if history["PlaybackPositionTicks"]:
            resume = page["playback"]["next"]
            assert resume["itemId"].replace("-", "") == item
            assert resume["positionTicks"] == history["PlaybackPositionTicks"]
    outcome(same=False)
    print("A restart before indexing a container change kept languages, subtitles off and all progress.", flush=True)

    # A duplicate Japanese dub and no English subtitles. Stale numbers would
    # select Japanese and French. The profile requests English and German.
    staged = stage(["jpn", "jpn", "eng"], ["fre", "ger"], "mp4")
    staged.replace(video)
    publish(1, [event])
    admin.run_task("RefreshLibrary")
    fallback = [[3, 5], [3, -1], [3, 5]]
    wait_for(lambda: check(fallback))
    wait_for(consumed)
    assert state() == saved
    outcome("Profile", "Profile", count=2)
    if args.playwright:
        subprocess.run(["node", str(ROOT / "tests/health_browser.cjs")], check=True, text=True, input=json.dumps({
            "base": admin.base, "username": "Fixture", "password": secret, "replacement": True,
            "playwright": str(args.playwright.resolve()), "output": str(args.output.resolve()) if args.output else None,
        }))
    print("Ambiguous audio and missing subtitles fell back to the profile independently.", flush=True)

    # Ensure defaults really remain defaults, not newly pinned track numbers.
    config = admin.call("/Users/Me")["Configuration"]
    config.update(SubtitleLanguagePreference="fra")
    admin.call(f"/Users/{first}/Configuration", "POST", config, 204)
    check([[3, 4], [3, -1], [3, 5]])
    configure(*viewers[0])

    # Make a new choice after the reindex, before the next automatic pass.
    # A second remembered choice proves that the pass actually ran.
    choose(viewers[0], 3, 4)
    staged = stage(["jpn", "eng"], ["ger", "eng"], "mp4")
    admin.call(config_url, "POST", dict(admin.call(config_url), EnableAutomaticUpdates=False), 204)
    staged.replace(video)
    publish(1, [event])
    admin.run_task("RefreshLibrary")
    choose(viewers[1], 1, 4)
    changed = state()
    assert changed[1] != saved[1]
    restart()
    assert not consumed() and state() == changed
    admin.call(config_url, "POST", dict(admin.call(config_url), EnableAutomaticUpdates=True), 204)
    admin.run_task("RefreshLibrary")
    preferred = [[2, 3], [1, 4], [2, 3]]
    wait_for(lambda: check(preferred))
    wait_for(consumed)
    assert state() == changed
    outcome("Changed", "Changed", history="Changed")

    # English moves out of the container. Companion links the subtitle,
    # Jellyfin indexes it on the next probe and only then can we remap.
    staged = stage(["eng", "jpn"], ["ger"], "mp4")
    receipt, = registry.glob("track-choice-*.json")
    recovery = receipt.read_bytes()
    staged.replace(video)
    video.with_suffix(".en.srt").write_bytes((root / "cache/fixture.srt").read_bytes())
    publish(1, [event])
    admin.run_task("RefreshLibrary")
    wait_for(lambda: next((registry / "library").rglob("S02E01.en.srt"), None))
    restart()
    admin.run_task("RefreshLibrary")
    # External tracks can be indexed before the video. Check the actual
    # languages and the selected sidecar instead of assuming its number.
    def external():
        if [playback(*v)[2] for v in viewers] != [("eng", "deu"), ("jpn", "eng"), ("eng", "deu")]:
            return False
        uid, client = viewers[1]
        info = client.call(f"/Items/{item}/PlaybackInfo?userId={uid}")["MediaSources"][0]
        return any(s["Type"] == "Subtitle" and s["Index"] == info.get("DefaultSubtitleStreamIndex")
                   and s.get("IsExternal") and s.get("Language") == "eng" for s in info["MediaStreams"])

    wait_for(external)
    wait_for(consumed)
    assert state() == changed
    # A fast server can finish before the restart clears recent results.
    # The replay below checks the report after a known restart boundary.
    print("An embedded subtitle moved to an external file without losing the choice.", flush=True)

    # Simulate interruption between the final viewer write and removing
    # the receipt. Replaying a completed handoff must be a no-op.
    receipt.write_bytes(recovery)
    receipt.chmod(0o600)
    restart()
    admin.run_task("RefreshLibrary")
    wait_for(consumed)
    assert external() and state() == changed
    outcome()
    assert not any(i["review"] for i in admin.call("/RyokanCompanion/Health")["issues"])
    print("A newer selection took priority and survived a restart and metadata scan.", flush=True)

    # Size/date updates may precede the stream index. An unchanged list
    # needs a second observation after a grace period, even across a restart.
    staged = stage(["eng", "jpn"], ["ger"], "mp4")
    staged.replace(video)
    publish(1, [event])
    admin.run_task("RefreshLibrary")
    observed = wait_for(lambda: json.loads(receipt.read_text())["change"]["unchangedSince"])
    restart()
    admin.run_task("RefreshLibrary")
    assert json.loads(receipt.read_text())["change"]["unchangedSince"] == observed
    wait_for(lambda: any(i["kind"] == "Tracks" and not i["review"] for i in health()["issues"]))
    assert external() and state() == changed
    assert not results()
    print("An unchanged stream list stayed pending across a second scan and restart.", flush=True)

    # A server upgrade can leave a receipt written before playback checks.
    # Load that exact schema without reporting data it never captured.
    previous = json.loads(receipt.read_bytes())
    change = previous["change"]

    def digest():
        return hashlib.sha256(json.dumps(change, separators=(",", ":")).encode()).hexdigest().upper()

    assert digest() == previous["digest"]
    del change["baseline"]
    change["viewers"] = [c for c in change["viewers"] if c["audio"] is not None or c["subtitle"] is not None]
    for choice in change["viewers"]:
        choice.pop("attachedOnly", None)
    previous["digest"] = digest()
    receipt.write_text(json.dumps(previous))
    restart()
    admin.run_task("RefreshLibrary")
    wait_for(lambda: any(i["kind"] == "Tracks" for i in health()["issues"]))
    assert json.loads(receipt.read_text()) == previous and not results()
    assert external() and state() == changed
    print("The prior version's receipt survived an upgrade without a false verification.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
