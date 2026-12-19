"""Check the native primary-image API with identical source covers and different release roles."""
import json
import uuid
from urllib.request import Request, urlopen

from library import ACTIVATE, PREPARE, group, release
from verify import ASSEMBLY, GUID, Jellyfin, docker, fixture_url, main, wait_for, write_media


def run(args, root, container, base):
    app = Jellyfin(base)
    wait_for(lambda: app.call("/health", raw=True) == "Healthy")
    user = app.setup("PosterFixture", uuid.uuid4().hex)
    parts = [release(100, "First Series"), release(101, "Required OVA", "ova"),
             release(102, "Extra (OVA)", "ova"), release(103, "The Movie: Finale", "movie"),
             release(104, "Nova", "ova")]
    write_media(root, container, parts)
    guide = group(100, "Poster fixture", [{"title": "Guide", "releases": parts}], parts[:2])
    catalog = root / "media/.ryokan-franchises.json"

    def publish():
        temp = catalog.with_suffix(".tmp")
        temp.write_text(json.dumps({"schemaVersion": 1, "franchises": [guide]}))
        temp.replace(catalog)

    def covers():
        return {r["aniListId"]: (root / "media" / r["alias"] / "poster.png").read_bytes() for r in parts}

    original = covers()
    assert len(set(original.values())) == 1
    publish()
    app.call("/Library/VirtualFolders?name=Anime&collectionType=tvshows&paths=/media&refreshLibrary=false", "POST",
             {"LibraryOptions": {"EnableRealtimeMonitor": False, "EnableAutomaticSeriesGrouping": False,
              "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []}
                              for k in ("Series", "Season", "Episode")]}}, 204)
    app.run_task("RefreshLibrary")
    app.run_task(PREPARE)
    app.run_task(ACTIVATE)
    series, = app.items("Series")
    seasons = {int(s["ProviderIds"]["AniList"]): s["Id"]
               for s in app.items("Season", ParentId=series["Id"], Fields="ProviderIds")}

    def labels():
        shelf = app.call(f"/Shows/{series['Id']}/Seasons?userId={user}&fields=ProviderIds")
        return {int(s["ProviderIds"]["AniList"]): s["Name"] for s in shelf["Items"]}

    original_labels = {100: "First Series", 101: "Required OVA", 102: "Extra (OVA)",
                       103: "The Movie: Finale", 104: "Nova · OVA"}
    assert labels() == original_labels

    def primary(id):
        return next((i for i in app.call(f"/Items/{id}/Images") if i["ImageType"] == "Primary"), {})

    def artwork(id):
        request = Request(f"{base}/Items/{id}/Images/Primary?format=Jpg&maxWidth=200",
                          headers={"Authorization": f'MediaBrowser Token="{app.token}"'})
        with urlopen(request, timeout=10) as image:
            assert image.headers.get_content_type() == "image/jpeg"
            return image.read()

    def cache_path(id):
        return primary(id).get("Path", "").startswith("/cache/ryokan-season-posters/")

    wait_for(lambda: all(cache_path(s) for s in seasons.values()), 120)
    before = {provider: artwork(id) for provider, id in seasons.items()}
    assert before[101] == before[102]  # No optional designation in the older catalog.
    assert len(set(before.values())) == 3  # TV, OVA and movie on identical artwork.
    series_cover = artwork(series["Id"])
    assert series_cover not in before.values() and not cache_path(series["Id"])

    parts[2]["optional"] = True
    publish()
    app.run_task("RefreshLibrary")
    wait_for(lambda: artwork(seasons[102]) != before[102], 120)
    assert labels() == {**original_labels, 102: "Extra (OVA) · Optional"}
    assert app.call(f"/Items/{seasons[102]}?userId={user}")["Name"] == "Extra (OVA)"
    after = {provider: artwork(id) for provider, id in seasons.items()}
    assert len(set(after.values())) == 4 and after[101] == before[101]
    assert after[100] == before[100] and after[103] == before[103]
    assert original == covers() and artwork(series["Id"]) == series_cover
    # A repeat scan must reuse the same primary image and cache tag.
    image = primary(seasons[102])
    app.run_task("RefreshLibrary")
    assert primary(seasons[102]) == image and artwork(seasons[102]) == after[102]
    del parts[2]["optional"]
    publish()
    app.run_task("RefreshLibrary")
    wait_for(lambda: artwork(seasons[102]) == before[102], 120)
    assert labels() == original_labels
    assert original == covers()
    # Reopen a saved registration with a newer catalog key, without
    # allowing the automatic updater to rewrite the test cases.
    config = f"/Plugins/{GUID}/Configuration"
    app.call(config, "POST", dict(app.call(config), EnableAutomaticUpdates=False), 204)
    registry = root / "config/plugins" / ASSEMBLY / "native-franchise/library-groups.json"
    initial = registry.read_text()
    guide_key = "ryokan:" + uuid.uuid4().hex

    def reopen(change):
        docker("stop", container)
        saved = json.loads(initial)
        entry, = saved["groups"]
        entry["guide"]["franchiseId"] = guide_key
        change(entry["guide"])
        registry.write_text(json.dumps(saved))
        docker("start", container)
        app.base = fixture_url(container)
        wait_for(lambda: app.call("/health", raw=True) == "Healthy")

    def wrong_folder(saved):
        saved["storylines"][0]["releases"][-1]["alias"] = "Unrelated"

    def missing_member(saved):
        saved["storylines"][0]["releases"].pop()
        saved["releaseOrder"].pop()

    for invalidate in (wrong_folder, missing_member, lambda g: g.update(ownerId=101)):
        reopen(invalidate)
        assert labels()[104] == "Nova (OVA)"
        app.call(f"/RyokanCompanion/Guide/{series['Id']}", expected=404, raw=True)
        wait_for(lambda: all(primary(s) and not cache_path(s) for s in seasons.values()), 60)

    reopen(lambda g: None)
    wait_for(lambda: all(cache_path(s) for s in seasons.values()), 60)
    assert labels() == original_labels and original == covers()
    guide_path = f"/RyokanCompanion/Guide/{series['Id']}"
    assert app.call(guide_path)["route"]
    # Reidentifying a season in Jellyfin does not update the registry.
    item = app.call(f"/Items/{seasons[104]}?userId={user}")
    app.call(f"/Items/{seasons[104]}", "POST", dict(item, ProviderIds={"AniList": "999"}), 204)
    assert labels()[999] == "Nova (OVA)"
    app.call(guide_path, expected=404, raw=True)
    if args.output:
        for id, data in after.items():
            (args.output / f"synthetic-season-{id}.jpg").write_bytes(data)
    print("Verified native TV, OVA, optional OVA, and movie posters. Source and series covers stayed intact; removing the optional flag restored the original label.", flush=True)


if __name__ == "__main__":
    main(run, install_current=True)
