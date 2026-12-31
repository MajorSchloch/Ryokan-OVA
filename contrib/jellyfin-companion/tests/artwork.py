"""Artwork from local, verified releases without changing viewer records."""
import base64
import json
import subprocess
import uuid
from urllib.request import Request, urlopen

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, Jellyfin, docker, fixture_url, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    uid = app.setup("ArtworkFixture", uuid.uuid4().hex)
    guides = []
    for i, title in enumerate(("River", "Valley", "Mountain")):
        owner = 960001 + 2 * i
        parts = [release(owner, title + " One"), release(owner + 1, title + " Two", "tv", "sequel", owner)]
        guide = group(owner, title, [{"title": "Sequence", "releases": parts}], parts)
        guide["metadataReleaseIds"] = [owner] if i == 1 else [owner, owner + 1]
        guides.append(guide)
    media = root / "media"
    write_media(root, container, [p for g in guides for p in g["route"]])
    docker("exec", container, "/usr/lib/jellyfin-ffmpeg/ffmpeg", "-hide_banner", "-loglevel", "error",
           "-f", "lavfi", "-i", "color=c=orange:s=480x270", "-frames:v", "1", "/media/wide.jpg")
    art = (media / "wide.jpg").read_bytes()
    (media / "wide.jpg").unlink()
    for g in guides:
        # The source NFO contains no <fanart> reference. Jellyfin should
        # discover the sibling file without resolving a bare path as a URL.
        (media / g["route"][1]["alias"] / "backdrop.jpg").write_bytes(art)
    (media / "Mountain One" / "backdrop.jpg").write_bytes(art)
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

    def images(item, kind="Primary"):
        return [i["Path"] for i in app.call(f"/Items/{item}/Images") if i["ImageType"] == kind]

    app.run_task("RefreshLibrary")
    sources = {i["Name"]: i["Id"] for i in app.items("Series")}
    assert images(sources["River Two"], "Backdrop") == ["/media/River Two/backdrop.jpg"]
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    shows = {i["Name"]: i["Id"] for i in app.items("Series")}
    assert not images(shows["River"], "Backdrop")
    assert not images(shows["Valley"], "Backdrop")
    original = images(shows["Mountain"], "Backdrop")
    assert len(original) == 1
    registry = root / "config/plugins" / ASSEMBLY / "native-franchise/library-groups.json"
    initial = registry.read_bytes()
    episodes = {(e["SeriesName"], e["ParentIndexNumber"]): e["Id"] for e in app.items("Episode")}
    watch, resume = episodes["River", 1], episodes["River", 2]
    app.call(f"/UserPlayedItems/{watch}?userId={uid}", "POST")
    app.call(f"/UserItems/{resume}/UserData?userId={uid}", "POST",
             {"PlaybackPositionTicks": 370000000, "IsFavorite": True})

    def progress():
        return [app.call(f"/UserItems/{e}/UserData?userId={uid}") for e in (watch, resume)]

    saved = progress()
    season = app.items("Season", ParentId=shows["River"])[0]["Id"]

    def poster():
        return next((root / p.lstrip("/") for p in images(season) if "ryokan-season-posters" in p), None)

    # Uploaded images can be outside the release directory. Leave both
    # their indexed paths and their original bytes untouched.
    custom = [app.items("Season", ParentId=shows["Mountain"])[0]["Id"], episodes["Valley", 1]]
    uploads = {}
    for item in custom:
        request = Request(f"{base}/Items/{item}/Images/Primary", data=base64.b64encode(art), method="POST",
                          headers={"Authorization": f'MediaBrowser Token="{app.token}"', "Content-Type": "image/jpeg"})
        with urlopen(request, timeout=10) as response:
            assert response.status == 204
        uploaded, = images(item)
        assert "ryokan-season-posters" not in uploaded
        uploads[item] = uploaded

    cached = wait_for(poster)
    original_poster = cached.read_bytes()
    assert not images(watch) and not images(resume)
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=True), 204)
    docker("stop", container)
    cached.write_bytes(b"broken cache")
    # A corrupt owner image must not mask a valid, approved fallback.
    damaged = media / "River One/backdrop.jpg"
    damaged.write_bytes(art[:100])
    first = next((media / "River One/Season 01").glob("*.mp4"))
    second = next((media / "River Two/Season 01").glob("*.mp4"))
    first.with_name(first.stem + "-thumb.jpg").write_bytes(art)
    video = next((media / "Valley One/Season 01").glob("*.mp4"))
    video.with_name(video.stem + "-thumb.png").write_bytes((media / "Valley One/poster.png").read_bytes())
    # Competing sidecars must not be resolved by filesystem ordering.
    second.with_name(second.stem + "-thumb.jpg").write_bytes(art)
    second.with_suffix(".jpg").write_bytes(art)
    docker("start", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    wait_for(lambda: app.call("/RyokanCompanion/Health")["status"] == "Checked", 90)
    wait_for(lambda: cached.read_bytes() == original_poster)
    assert registry.read_bytes() == initial and progress() == saved
    path, = images(shows["River"], "Backdrop")
    assert (root / path.lstrip("/")).read_bytes() == art
    assert not images(shows["Valley"], "Backdrop")
    assert images(shows["Mountain"], "Backdrop") == original
    thumb, = images(watch)
    assert thumb.startswith("/cache/ryokan-season-posters/") and (root / thumb.lstrip("/")).read_bytes() == art
    assert not images(resume)
    assert not app.call("/RyokanCompanion/Health")["issues"]
    assert damaged.read_bytes() == art[:100]

    # Evict both private cache entries while Jellyfin still indexes them.
    thumb_file = root / thumb.lstrip("/")
    receipt = cached.with_suffix(".source")
    owner = receipt.read_bytes()
    docker("stop", container)
    for file in (cached, receipt, thumb_file):
        file.unlink()
    docker("start", container)
    app.base = fixture_url(container)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    wait_for(lambda: cached.exists() and thumb_file.exists(), 90)
    assert cached.read_bytes() == original_poster and receipt.read_bytes() == owner
    assert images(watch) == [thumb] and thumb_file.read_bytes() == art and not images(resume)
    assert images(shows["Mountain"], "Backdrop") == original
    assert registry.read_bytes() == initial and progress() == saved
    for item, uploaded in uploads.items():
        assert images(item) == [uploaded] and (root / uploaded.lstrip("/")).read_bytes() == art
    assert "Image location backdrop.jpg" not in subprocess.check_output(
        ["docker", "logs", container], text=True, stderr=subprocess.STDOUT)
    print("Verified local backdrop discovery, authorized fallback, cached season poster, episode thumbnails and playback.")


if __name__ == "__main__":
    main(run, install_current=True)
