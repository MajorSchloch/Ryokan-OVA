//! Unseen source numbering must be inferred before wanted-file selection.
//! These tests never seed a reviewed decision or invoke a review/picker route.
use super::*;
use ryokan::models::{episode_tags, grabbed_torrents};
use ryokan::services::download_client::DownloadItemState;
use ryokan::services::release_numbering::ReleaseMapping;
use ryokan::services::source_numbering::ProofOrigin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[path = "existing_bound_sources.rs"]
mod existing_bound_sources;
#[path = "finished_add_backfill.rs"]
mod finished_add_backfill;
#[path = "indexed_range.rs"]
mod indexed_range;
#[path = "prologue_pack.rs"]
mod prologue_pack;
#[path = "root_pack_discovery.rs"]
mod root_pack_discovery;
#[path = "season_pack_timeout.rs"]
mod season_pack_timeout;

#[derive(Clone)]
struct Source {
    hash: String,
    view: u64,
    title: String,
    files: Vec<String>,
    entries: Vec<(i64, String, i32, i32)>,
    root: i64,
    description: &'static str,
}

fn dr_source() -> Source {
    let folder = "Dr. Stone Science Future Complete";
    Source {
        hash: "dddddddddddddddddddddddddddddddddddddddd".into(),
        view: 990037,
        title: "[Witness] Dr. Stone: Science Future (01-37) [1080p WEB-DL AAC] [Batch]".into(),
        files: (1..=37)
            .map(|n| {
                format!(
                    "{folder}/[Witness] Dr Stone - Science Future - {n:02} [1080p WEB-DL AAC].mkv"
                )
            })
            .collect(),
        entries: vec![
            (172019, "Dr. Stone: Science Future".into(), 12, 22),
            (189117, "Dr. Stone: Science Future Cour 2".into(), 12, 12),
            (199221, "Dr. Stone: Science Future Cour 3".into(), 13, 24),
        ],
        root: 172019,
        description: "Source: CR WEB-DL; full English subtitles",
    }
}

fn lagoon_source() -> Source {
    let folder = "[Legion] Black Lagoon Season 1+2+OVA [BD x264 1080p 10bit FLAC][Dual Audio]";
    Source {
        hash: "91a564c6d0f605344b67cef81eeab3199d61872b".into(),
        view: 1428087,
        title: "[Legion] Black Lagoon Seasons 1-2 + OVA (BD 1080p x264 Hi10P FLAC Dual Audio)".into(),
        files: (1..=29).map(|n| format!("{folder}/[Legion] Black Lagoon - {n:02} [BD x264 1080p 10bit FLAC][Dual Audio].mkv")).collect(),
        entries: vec![(889, "Black Lagoon".into(), 12, 0), (1519, "Black Lagoon: The Second Barrage".into(), 12, 12)],
        root: 889,
        description: "Source: Blu-ray; full English subtitles",
    }
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn published_page(source: &Source, hash: &str, names: &[String]) -> String {
    let folder = names
        .first()
        .and_then(|name| name.rsplit_once('/'))
        .map(|(folder, _)| folder);
    let leaves: String = names
        .iter()
        .map(|name| {
            let name = if folder.is_some() {
                name.rsplit('/').next().unwrap()
            } else {
                name
            };
            format!(
                "<li><i class=\"fa fa-file\"></i>{}<span class=\"file-size\">(1 GiB)</span></li>",
                escape(name)
            )
        })
        .collect();
    let tree = if let Some(folder) = folder {
        format!(
            "<li><a class=\"folder\"><i class=\"fa fa-folder\"></i>{}</a><ul>{leaves}</ul></li>",
            escape(folder)
        )
    } else {
        leaves
    };
    format!(
        "<div class=\"panel\"><div class=\"panel-heading\"><h3 class=\"panel-title\">{}</h3></div><div class=\"panel-footer\"><a class=\"card-footer-item\" href=\"magnet:?xt=urn:btih:{hash}\">Magnet</a></div></div><div id=\"torrent-description\">{}</div><div class=\"panel\"><div class=\"panel-heading\"><h3 class=\"panel-title\">File list</h3></div><div class=\"torrent-file-list panel-body\"><ul>{tree}</ul></div></div>",
        escape(&source.title),
        source.description
    )
}

async fn serve(server: &MockServer, source: &Source, page: Option<String>) {
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(nyaa_results_page(&nyaa_row(
                &source.hash,
                source.view,
                &source.title,
                "40 GiB",
                30,
            ))),
        )
        .mount(server)
        .await;
    if let Some(page) = page {
        Mock::given(method("GET"))
            .and(path(format!("/view/{}", source.view)))
            .respond_with(ResponseTemplate::new(200).set_body_string(page))
            .mount(server)
            .await;
    }
    set_nyaa_base(&server.uri());
}

struct StrictAutomaticClient {
    db: sqlx::SqlitePool,
    hash: String,
    expected_provider: i64,
    occupied: Mutex<Option<(DownloadItem, Vec<DownloadFile>)>>,
    occupied_reads: AtomicUsize,
    stranded: Mutex<Option<Vec<u8>>>,
    expected_episodes: Vec<i32>,
    expected_names: Vec<String>,
    proof_origin: Mutex<ProofOrigin>,
    view: u64,
    item: Mutex<DownloadItem>,
    files: Mutex<Vec<DownloadFile>>,
    added: AtomicBool,
    paused: AtomicBool,
    timeout_once: Mutex<Option<String>>,
    metadata_unavailable: AtomicBool,
    ignore_priority: AtomicBool,
    adds: AtomicUsize,
    resumes: AtomicUsize,
}

#[async_trait]
impl DownloadClient for StrictAutomaticClient {
    async fn test(&self) -> Result<String, String> {
        Ok("strict automatic fixture".into())
    }
    async fn add_torrent(&self, _: &str, _: &str) -> Result<AddOutcome, String> {
        panic!("automatic bound source cannot use an unpaused whole add")
    }
    async fn add_torrent_paused(&self, _: &str, _: &str) -> Result<AddOutcome, String> {
        panic!("automatic bound source cannot use legacy paused preparation")
    }
    async fn add_torrent_with_file_filter(
        &self,
        _: &str,
        _: &str,
        _: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        panic!("automatic bound source cannot fall back to optional selection")
    }
    async fn add_torrent_metadata_only(&self, hash: &str) -> Result<AddOutcome, String> {
        self.adds.fetch_add(1, Ordering::SeqCst);
        if let Some(first) = self.timeout_once.lock().unwrap().take() {
            assert_eq!(hash, first);
            return Err("Metadata-only preparation timed out.".into());
        }
        assert_eq!(hash, self.hash);
        if self.metadata_unavailable.load(Ordering::SeqCst) {
            return Err("Metadata-only preparation timed out.".into());
        }
        assert!(
            !self.added.swap(true, Ordering::SeqCst),
            "one source must create only one client job"
        );
        self.paused.store(true, Ordering::SeqCst);
        Ok(AddOutcome::Added)
    }
    async fn confirms_torrent_absent(&self, hash: &str) -> Result<bool, String> {
        Ok(self.stranded.lock().unwrap().is_some()
            && self.hash != hash
            && self
                .occupied
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|(item, _)| item.hash != hash))
    }
    async fn stranded_pack_metadata(&self, hash: &str, _: &str) -> Result<Option<Vec<u8>>, String> {
        let bytes = self.stranded.lock().unwrap().clone();
        if bytes.is_some() {
            assert_eq!(hash, self.hash);
        }
        Ok(bytes)
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        let mut items = Vec::new();
        if let Some((item, _)) = self.occupied.lock().unwrap().clone() {
            items.push(item);
        }
        if self.added.load(Ordering::SeqCst) {
            items.push(self.item.lock().unwrap().clone());
        }
        Ok(items)
    }
    async fn get_files(&self, hash: &str) -> Result<Vec<DownloadFile>, String> {
        if let Some((item, files)) = self.occupied.lock().unwrap().as_ref()
            && hash == item.hash
        {
            self.occupied_reads.fetch_add(1, Ordering::SeqCst);
            return Ok(files.clone());
        }
        assert_eq!(hash, self.hash);
        Ok(self.files.lock().unwrap().clone())
    }
    async fn pause(&self, hash: &str) -> Result<(), String> {
        assert_eq!(hash, self.hash);
        self.paused.store(true, Ordering::SeqCst);
        Ok(())
    }
    async fn resume(&self, hash: &str) -> Result<(), String> {
        assert_eq!(hash, self.hash);
        assert!(self.paused.load(Ordering::SeqCst));
        let grabs = grabbed_torrents::get_all_pending(&self.db).await.unwrap();
        let grab = grabs
            .iter()
            .find(|grab| grab.hash == hash)
            .expect("payload cannot resume before durable ownership");
        let owner = ryokan::models::series::get_by_id(&self.db, grab.series_id)
            .await
            .unwrap()
            .expect("durable release owner");
        assert_eq!(owner.anilist_id, self.expected_provider);
        assert_eq!(grab.episode_numbers, self.expected_episodes);
        let mapping = grabbed_torrents::get_release_mapping(&self.db, grab.id)
            .await
            .unwrap()
            .expect("durable mapping before payload");
        let proof = mapping.bound_source().unwrap();
        let expected_origin = *self.proof_origin.lock().unwrap();
        assert_eq!(proof.origin().unwrap(), expected_origin);
        if expected_origin == ProofOrigin::AutomaticUnique {
            assert_automatic_provenance(proof, self.view);
        }
        let files = self.files.lock().unwrap().clone();
        let wanted: Vec<_> = files
            .iter()
            .map(|file| (file.name.as_str(), file.wanted))
            .collect();
        mapping.validate_bound_files(hash, &wanted).unwrap();
        let mut actual: Vec<_> = files
            .iter()
            .filter(|file| file.wanted)
            .map(|file| file.name.clone())
            .collect();
        let mut expected = self.expected_names.clone();
        actual.sort();
        expected.sort();
        assert_eq!(
            actual, expected,
            "actual wanted names must be read back before payload"
        );
        self.resumes.fetch_add(1, Ordering::SeqCst);
        self.paused.store(false, Ordering::SeqCst);
        Ok(())
    }
    async fn delete(&self, _: &str, _: bool) -> Result<(), String> {
        panic!("a proof hold must not delete data")
    }
    async fn set_file_wanted(
        &self,
        hash: &str,
        indices: &[usize],
        wanted: bool,
    ) -> Result<(), String> {
        assert_eq!(hash, self.hash);
        assert!(self.paused.load(Ordering::SeqCst));
        if self.ignore_priority.load(Ordering::SeqCst) {
            return Ok(());
        }
        let mut files = self.files.lock().unwrap();
        for index in indices {
            files[*index].wanted = wanted;
        }
        Ok(())
    }
    fn sonarr_impl_name(&self) -> &'static str {
        "QBittorrent"
    }
}

async fn fixture(
    source: &Source,
    target: i64,
    episodes: &[i32],
    raw_numbers: &[usize],
) -> (tempfile::TempDir, AppState, i64, Arc<StrictAutomaticClient>) {
    let temp = tempfile::tempdir().unwrap();
    let state = build_state().await;
    let mut cfg = default_config();
    cfg.media_root = temp.path().join("library").to_string_lossy().into();
    std::fs::create_dir(temp.path().join("library")).unwrap();
    cfg.post_processing_enabled = true;
    cfg.post_processing_mode = "copy".into();
    // This module tests numbering/dispatch/replay; actual language acceptance
    // has independent media-requirement tests and production pilot receipts.
    cfg.media_requirements_enabled = false;
    cfg.required_subtitle_languages.clear();
    cfg.required_audio_languages.clear();
    ryokan::models::config::save_config(&state.db, &cfg)
        .await
        .unwrap();
    let mut target_sid = None;
    for (id, title, count, offset) in &source.entries {
        let sid = seed_series_with_cache(&state, *id, title).await;
        sqlx::query("UPDATE series SET format='TV',status='FINISHED',episodes=?,monitor_mode='all',allow_upgrades=0,cumulative_prior_episodes=?,cumulative_offset_known=1 WHERE id=?")
            .bind(count).bind(offset).bind(sid).execute(&state.db).await.unwrap();
        let mut detail = detail_for(*id, title);
        detail.episodes = Some(*count);
        ryokan::models::metadata_cache::upsert(&state.db, sid, *id, None, &detail)
            .await
            .unwrap();
        if *id == target {
            target_sid = Some(sid);
            for episode in episodes {
                ryokan::models::monitoring::set_episode_monitored(&state.db, sid, *episode, true)
                    .await
                    .unwrap();
            }
        }
    }
    let sid = target_sid.unwrap();
    let client = install_client(&state, &temp, source, target, episodes, raw_numbers).await;
    let reviews: i64 = sqlx::query_scalar("SELECT count(*) FROM source_numbering_decisions")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(
        reviews, 0,
        "unseen-source fixture cannot preload review decisions"
    );
    (temp, state, sid, client)
}

async fn install_client(
    state: &AppState,
    temp: &tempfile::TempDir,
    source: &Source,
    provider_id: i64,
    episodes: &[i32],
    raw_numbers: &[usize],
) -> Arc<StrictAutomaticClient> {
    let path = temp.path().join("downloads");
    let client = Arc::new(StrictAutomaticClient {
        db: state.db.clone(),
        hash: source.hash.clone(),
        expected_provider: provider_id,
        occupied: Mutex::new(None),
        occupied_reads: AtomicUsize::new(0),
        stranded: Mutex::new(None),
        expected_episodes: episodes.to_vec(),
        expected_names: raw_numbers
            .iter()
            .map(|n| source.files[n - 1].clone())
            .collect(),
        proof_origin: Mutex::new(ProofOrigin::AutomaticUnique),
        view: source.view,
        item: Mutex::new(DownloadItem {
            hash: source.hash.clone(),
            name: source.title.clone(),
            size: 100,
            progress: 0.0,
            dlspeed: 0,
            state: "paused".into(),
            category: "anime".into(),
            eta: 0,
            save_path: path.to_string_lossy().into(),
            content_path: path.to_string_lossy().into(),
            state_kind: DownloadItemState::Paused,
            seeding_done: false,
        }),
        files: Mutex::new(
            source
                .files
                .iter()
                .map(|name| DownloadFile {
                    name: name.clone(),
                    size: 100,
                    progress: 0.0,
                    wanted: true,
                })
                .collect(),
        ),
        added: AtomicBool::new(false),
        paused: AtomicBool::new(true),
        timeout_once: Mutex::new(None),
        metadata_unavailable: AtomicBool::new(false),
        ignore_priority: AtomicBool::new(false),
        adds: AtomicUsize::new(0),
        resumes: AtomicUsize::new(0),
    });
    let mut clients = std::collections::HashMap::new();
    clients.insert(1, client.clone() as Arc<dyn DownloadClient>);
    *state.download_clients.write().await = Arc::new(DownloadClientPool {
        clients,
        default_torrent_id: Some(1),
        default_usenet_id: None,
    });
    client
}

async fn search(state: &AppState, sid: i64, episode: i32) -> usize {
    auto_search_episode(
        axum::extract::State(state.clone()),
        axum::extract::Path((sid, episode)),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .unwrap()
    .0
    .grabbed
    .len()
}

fn assert_automatic_provenance(
    proof: &ryokan::services::source_numbering::BoundSourceProof,
    view: u64,
) {
    assert_eq!(
        proof.version, 2,
        "unseen automatic proof must carry its own provenance"
    );
    let value = serde_json::to_value(proof).unwrap();
    let provenance = &value["provenance"];
    assert_eq!(provenance["origin"], "automatic_unique");
    assert_eq!(provenance["evidence"]["verifier_version"], 1);
    let scope = provenance["evidence"]["scope_fingerprint"]
        .as_str()
        .expect("automatic scope fingerprint");
    assert_eq!(scope.len(), 64);
    assert!(
        scope
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    assert_eq!(
        provenance["evidence"]["publication_url"],
        format!(
            "{}/view/{view}",
            std::env::var("RYOKAN_NYAA_API_BASE").unwrap()
        )
    );
}

async fn saved(state: &AppState, source: &Source, episodes: &[i32]) -> ReleaseMapping {
    let mapping = pending_mapping(state, episodes).await;
    let proof = mapping.bound_source().unwrap();
    assert_automatic_provenance(proof, source.view);
    assert_eq!(proof.info_hash, source.hash);
    assert_eq!(proof.domain.root_anilist_id, source.root);
    assert_eq!(proof.published_files.len(), source.files.len());
    mapping
}

async fn pending_mapping(state: &AppState, episodes: &[i32]) -> ReleaseMapping {
    let rows = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
    assert_eq!(rows.len(), 1, "{}", dump_logs(&state.db).await);
    assert_eq!(rows[0].episode_numbers, episodes);
    grabbed_torrents::get_release_mapping(&state.db, rows[0].id)
        .await
        .unwrap()
        .unwrap()
}

async fn finish_after_restart(state: &AppState, client: &StrictAutomaticClient) {
    finish_with_probe(state, client, None).await;
}

async fn finish_with_probe(
    state: &AppState,
    client: &StrictAutomaticClient,
    probe: Option<&serde_json::Value>,
) {
    let payloads = complete_wanted_files(client);
    if let Some(probe) = probe {
        for path in payloads {
            seed_probe(state, &path, probe).await;
        }
    }
    let restarted = build_test_app_state(state.db.clone(), None);
    *restarted.download_clients.write().await = state.download_clients.read().await.clone();
    ryokan::services::post_processing::run_once(&restarted).await;
}

fn complete_wanted_files(client: &StrictAutomaticClient) -> Vec<std::path::PathBuf> {
    let mut payloads = Vec::new();
    let mut item = client.item.lock().unwrap();
    item.state_kind = DownloadItemState::Seeding;
    item.state = "seeding".into();
    item.progress = 1.0;
    let mut files = client.files.lock().unwrap();
    for file in files.iter_mut().filter(|file| file.wanted) {
        let path = std::path::Path::new(&item.save_path).join(&file.name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("exact automatic source {}", file.name)).unwrap();
        file.progress = 1.0;
        payloads.push(path);
    }
    payloads
}

async fn seed_probe(state: &AppState, path: &std::path::Path, probe: &serde_json::Value) {
    let path = path.canonicalize().unwrap();
    let identity = ryokan::services::media_info::FileIdentity::from_metadata(
        &std::fs::metadata(&path).unwrap(),
    )
    .unwrap();
    ryokan::models::media_probe_cache::upsert_identified(
        &state.db,
        path.to_str().unwrap(),
        &identity.cache_key(),
        identity.size as i64,
        &probe.to_string(),
    )
    .await;
}

#[tokio::test]
async fn ordinary_episode_batch_fallback_checks_tracks_and_resolution_before_import() {
    let _gate = ENV_LOCK.lock().await;
    let id = 20613;
    let title = "Akame ga Kill!";
    let source = Source {
        hash: "7070707070707070707070707070707070707070".into(),
        view: 44001,
        title: "[Test Group] Akame ga Kill! (Season 1) [BD 1080p][Dual-Audio][Multi-Subs]".into(),
        files: (1..=24)
            .map(|n| format!("Akame ga Kill!/[Test Group] Akame ga Kill! - {n:02}.mkv"))
            .collect(),
        entries: vec![(id, title.into(), 24, 0)],
        root: id,
        description: "Blu-ray with Japanese audio and English subtitles",
    };
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    for (audio, subtitles, width, height, accepted, edition_conflict) in [
        ("jpn", "eng", 1920, 1080, true, false),
        ("eng", "eng", 1920, 1080, false, false),
        ("jpn", "deu", 1920, 1080, false, false),
        ("jpn", "eng", 854, 480, false, false),
        ("jpn", "eng", 1920, 1080, false, true),
    ] {
        let (temp, state, sid, client) = fixture(&source, id, &[21], &[21]).await;
        *client.proof_origin.lock().unwrap() = ProofOrigin::AutomaticEntryPack;
        let mut cfg = ryokan::models::config::get_config(&state.db)
            .await
            .unwrap()
            .unwrap();
        cfg.media_requirements_enabled = true;
        cfg.minimum_resolution = "720".into();
        cfg.target_resolution = "1080".into();
        cfg.required_audio_languages = "ja".into();
        cfg.required_subtitle_languages = "en".into();
        cfg.minimum_subtitle_check = true;
        ryokan::models::config::save_config(&state.db, &cfg)
            .await
            .unwrap();
        let mut incumbent = None;
        if edition_conflict {
            sqlx::query("UPDATE series SET allow_upgrades=1 WHERE id=?")
                .bind(sid)
                .execute(&state.db)
                .await
                .unwrap();
            let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id=?")
                .bind(sid)
                .fetch_one(&state.db)
                .await
                .unwrap();
            let path = temp
                .path()
                .join("library")
                .join(folder)
                .join("Season 01/Akame ga Kill! - S01E21 [BD 1080p].mkv");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"longer edition").unwrap();
            seed_probe(
                &state,
                &path,
                &serde_json::json!({"format":{"duration":"2800"},"streams":[
                    {"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},
                    {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}}
                ]}),
            )
            .await;
            incumbent = Some(path);
        }
        assert_eq!(
            search(&state, sid, 21).await,
            1,
            "{}",
            dump_logs(&state.db).await
        );
        assert_eq!(client.adds.load(Ordering::SeqCst), 1);
        assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
        let probe = serde_json::json!({"format":{"duration":"1400"},"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","width":width,"height":height},
            {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":audio}},
            {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":subtitles,"title":"Full subtitles"},"disposition":{"forced":0}}
        ]});
        finish_with_probe(&state, &client, Some(&probe)).await;
        let videos = structural_season_numbering::library_videos(&temp.path().join("library"));
        assert_eq!(
            videos.len(),
            usize::from(accepted || edition_conflict),
            "{}",
            dump_logs(&state.db).await
        );
        if accepted {
            assert!(videos[0].to_string_lossy().contains("S01E21"));
        }
        if let Some(path) = incumbent {
            assert_eq!(std::fs::read(path).unwrap(), b"longer edition");
        }
        let holds = ryokan::models::edition_review::for_episode(&state.db, sid, 21)
            .await
            .unwrap();
        assert_eq!(
            holds.len(),
            usize::from(edition_conflict),
            "{}",
            dump_logs(&state.db).await
        );
    }
    unset_nyaa_base();
}

#[path = "transport_retry_pack.rs"]
mod transport_retry_pack;

#[rstest::rstest]
#[case::first_season_check(false)]
#[case::between_season_checks(true)]
#[tokio::test]
async fn scheduled_backfill_retries_only_the_episode_rejected_during_partial_import(
    #[case] recent_pack_check: bool,
) {
    let _gate = ENV_LOCK.lock().await;
    let id = 99_837;
    let title = "Harbor Lanterns";
    let source = Source {
        hash: "8383838383838383838383838383838383838383".into(),
        view: 99_837,
        title: format!("[Fixture] {title} (01-04) [BD 1080p] [Batch]"),
        files: (1..=4)
            .map(|ep| format!("[Fixture] {title} - {ep:02} [1080p].mkv"))
            .chain(std::iter::once("NCOP.mkv".into()))
            .collect(),
        entries: vec![(id, title.into(), 4, 0)],
        root: id,
        description: "Blu-ray with Japanese audio and English subtitles",
    };
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    let wanted = [2, 4];
    let (temp, state, sid, client) = fixture(&source, id, &wanted, &[2, 4]).await;
    let mut cfg = ryokan::models::config::get_config(&state.db)
        .await
        .unwrap()
        .unwrap();
    cfg.rss_master_enabled = true;
    cfg.recent_episode_search_enabled = true;
    cfg.auto_redownload_failed = true;
    cfg.media_requirements_enabled = true;
    cfg.minimum_resolution = "720".into();
    cfg.target_resolution = "1080".into();
    cfg.required_audio_languages = "ja".into();
    cfg.required_subtitle_languages = "en".into();
    cfg.minimum_subtitle_check = true;
    ryokan::models::config::save_config(&state.db, &cfg)
        .await
        .unwrap();
    ryokan::models::monitoring::set_episode_monitored(&state.db, sid, 1, true)
        .await
        .unwrap();
    ryokan::models::monitoring::set_episode_monitored(&state.db, sid, 3, false)
        .await
        .unwrap();
    let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id=?")
        .bind(sid)
        .fetch_one(&state.db)
        .await
        .unwrap();
    let incumbent = temp
        .path()
        .join("library")
        .join(folder)
        .join(format!("Season 01/{title} - S01E01.mkv"));
    std::fs::create_dir_all(incumbent.parent().unwrap()).unwrap();
    std::fs::write(&incumbent, b"existing episode").unwrap();

    let mut hold = ryokan::models::library_activity::Event::new(
        "prior-episode-check",
        "Automatic episode check finished",
        Some(sid),
        title,
        "No eligible release found",
    );
    hold.provider_id = Some(id);
    hold.detail = serde_json::json!({
        "episode": 2, "airing_at": 0, "outcome": "held",
        "retry_at": chrono::Utc::now().timestamp() + 3600
    })
    .to_string();
    ryokan::models::library_activity::append(&state.db, hold).await;

    if recent_pack_check {
        let mut checked = ryokan::models::library_activity::Event::new(
            "previous-season-check",
            "Automatic season pack check started",
            Some(sid),
            title,
            "Checked",
        );
        checked.provider_id = Some(id);
        ryokan::models::library_activity::append(&state.db, checked).await;
        let rows = nyaa_row(&source.hash, source.view, &source.title, "4 GiB", 30)
            + &nyaa_row(
                "7474747474747474747474747474747474747474",
                99836,
                &format!("[Other] {title} - 04 [720p].mkv"),
                "90 MiB",
                120,
            );
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page(&rows)))
            .with_priority(1)
            .mount(&server)
            .await;
    }

    let mut turn = ryokan::services::recent_episodes::SearchTurn::default();
    let summary = ryokan::services::recent_episodes::run_once(&state, &mut turn)
        .await
        .unwrap();
    assert!(summary.contains("1 queued, 0 held, 0 errors"), "{summary}");
    assert!(
        summary.contains("Skipped individual searches for 1 episode"),
        "{summary}"
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
    let mapping = saved(&state, &source, &wanted).await;
    let tags = episode_tags::get_for_series(&state.db, sid).await.unwrap();
    assert_eq!(tags.len(), wanted.len());
    for ep in wanted {
        assert_eq!(tags[&ep].state, "grabbed");
    }

    let probe = serde_json::json!({"format":{"duration":"1440"},"streams":[
        {"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},
        {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},
        {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng","title":"Full subtitles"},"disposition":{"forced":0}}
    ]});
    let mut wrong_audio = probe.clone();
    wrong_audio["streams"][1]["tags"]["language"] = serde_json::json!("eng");
    for path in complete_wanted_files(&client) {
        let facts = if path.ends_with(&source.files[3]) {
            &wrong_audio
        } else {
            &probe
        };
        seed_probe(&state, &path, facts).await;
    }
    ryokan::services::post_processing::run_once(&state).await;
    let tags = episode_tags::get_for_series(&state.db, sid).await.unwrap();
    assert_eq!(tags[&2].state, "completed");
    assert_eq!(tags[&4].state, "failed");
    let sibling = incumbent.with_file_name(format!("{title} - S01E02.mkv"));
    let sibling_bytes = std::fs::read(&sibling).unwrap();
    let (imported, coverage): (i64, String) = sqlx::query_as(
        "SELECT id,imported_episode_coverage FROM grabbed_torrents WHERE hash=? AND state='imported' AND import_mode='partial'",
    )
    .bind(&source.hash)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&coverage).unwrap(),
        serde_json::json!({sid.to_string(): [2]})
    );

    let alternate = "9393939393939393939393939393939393939393";
    let alternate_name = format!("[Other] {title} - 04 [BD 1080p].mkv");
    let rows = nyaa_row(
        &source.hash,
        source.view,
        &format!("[Fixture] {title} - 04 [BD Remux 1080p].mkv"),
        "2 GiB",
        500,
    ) + &nyaa_row(alternate, 99_838, &alternate_name, "1 GiB", 30);
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nyaa_results_page(&rows)))
        .mount(&server)
        .await;
    let next_client = install_recording_default_torrent_client(&state).await;
    let summary = ryokan::services::recent_episodes::run_once(&state, &mut turn)
        .await
        .unwrap();
    assert!(
        summary.contains("1 queued, 0 held, 0 errors"),
        "{summary}\n{}",
        dump_logs(&state.db).await
    );
    let calls = next_client.add_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, alternate);
    let pending = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].episode_numbers, [4]);

    let retry_dir = temp.path().join("retry");
    std::fs::create_dir(&retry_dir).unwrap();
    let payload = retry_dir.join(&alternate_name);
    std::fs::write(&payload, b"different eligible source").unwrap();
    seed_probe(&state, &payload, &probe).await;
    let dir = retry_dir.to_string_lossy().into_owned();
    next_client.completed_for_import.lock().unwrap().push((
        DownloadItem {
            hash: alternate.into(),
            name: alternate_name.clone(),
            size: 25,
            progress: 1.0,
            dlspeed: 0,
            state: "seeding".into(),
            category: "anime".into(),
            eta: 0,
            save_path: dir,
            content_path: payload.to_string_lossy().into_owned(),
            state_kind: DownloadItemState::Seeding,
            seeding_done: false,
        },
        vec![DownloadFile {
            name: alternate_name,
            size: 25,
            progress: 1.0,
            wanted: true,
        }],
    ));
    ryokan::services::post_processing::run_once(&state).await;
    let retry_import: String = sqlx::query_scalar(
        "SELECT detail FROM library_activity WHERE grab_id=? AND action='Imported'",
    )
    .bind(pending[0].id)
    .fetch_one(&state.db)
    .await
    .unwrap();
    let retry_import: serde_json::Value = serde_json::from_str(&retry_import).unwrap();
    let rules = &retry_import["rules_at_import"];
    assert_eq!(retry_import["episodes"], serde_json::json!([4]));
    assert_eq!(rules["quality_gates_enabled"], true);
    assert_eq!(rules["minimum"], "720");
    assert_eq!(rules["target"], "1080");
    assert_eq!(rules["required_audio"], "ja");
    assert_eq!(rules["required_subtitles"], "en");
    assert_eq!(rules["minimum_selectable_subtitles"], true);
    assert_eq!(std::fs::read(&sibling).unwrap(), sibling_bytes);
    assert_eq!(std::fs::read(&incumbent).unwrap(), b"existing episode");
    let videos = structural_season_numbering::library_videos(&temp.path().join("library"));
    assert_eq!(
        videos.len(),
        wanted.len() + 1,
        "{}",
        dump_logs(&state.db).await
    );
    let tags = episode_tags::get_for_series(&state.db, sid).await.unwrap();
    for ep in wanted {
        assert_eq!(tags[&ep].state, "completed");
        assert!(
            videos
                .iter()
                .any(|path| path.to_string_lossy().contains(&format!("S01E{ep:02}")))
        );
    }
    assert!(!tags.contains_key(&3));
    assert_eq!(
        grabbed_torrents::get_release_mapping(&state.db, imported)
            .await
            .unwrap(),
        Some(mapping)
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn automatic_source_numbering_dr_continuity_pack_selects_twelve_without_review() {
    let _gate = ENV_LOCK.lock().await;
    let source = dr_source();
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    let (temp, state, sid, client) = fixture(&source, 172019, &[12], &[12]).await;
    assert_eq!(
        search(&state, sid, 12).await,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    let mapping = saved(&state, &source, &[12]).await;
    assert_eq!(mapping.bound_source().unwrap().selected_files.len(), 1);
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
    finish_after_restart(&state, &client).await;
    let videos = structural_season_numbering::library_videos(&temp.path().join("library"));
    assert_eq!(videos.len(), 1, "{}", dump_logs(&state.db).await);
    assert!(videos[0].to_string_lossy().contains("S01E12"));
    assert_eq!(
        episode_tags::get_for_series(&state.db, sid).await.unwrap()[&12].state,
        "completed"
    );
    let offset: i32 = sqlx::query_scalar("SELECT cumulative_prior_episodes FROM series WHERE id=?")
        .bind(sid)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(offset, 22);
    unset_nyaa_base();
}

#[tokio::test]
async fn automatic_source_numbering_legion_episode_selects_only_fifteen_as_three() {
    let _gate = ENV_LOCK.lock().await;
    let source = lagoon_source();
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    let (temp, state, sid, client) = fixture(&source, 1519, &[3], &[15]).await;
    client.files.lock().unwrap().reverse();
    assert_eq!(
        search(&state, sid, 3).await,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    let mapping = saved(&state, &source, &[3]).await;
    let proof = mapping.bound_source().unwrap();
    assert_eq!(proof.selected_files.len(), 1);
    assert_eq!(proof.selected_files[0].source_first, 15);
    assert_eq!(proof.selected_files[0].target_first, 3);
    finish_after_restart(&state, &client).await;
    let videos = structural_season_numbering::library_videos(&temp.path().join("library"));
    assert_eq!(videos.len(), 1, "{}", dump_logs(&state.db).await);
    assert!(videos[0].to_string_lossy().contains("S01E03"));
    let history: Vec<i32> =
        sqlx::query_scalar("SELECT episode_number FROM episode_grab_history WHERE series_id=?")
            .bind(sid)
            .fetch_all(&state.db)
            .await
            .unwrap();
    assert!(!history.is_empty());
    assert!(history.iter().all(|n| *n == 3));
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    unset_nyaa_base();
}

#[tokio::test]
async fn automatic_source_numbering_legion_batch_owns_only_second_barrage() {
    let _gate = ENV_LOCK.lock().await;
    let source = lagoon_source();
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    let episodes: Vec<_> = (1..=12).collect();
    let raw: Vec<_> = (13..=24).collect();
    let (temp, state, sid, client) = fixture(&source, 1519, &episodes, &raw).await;
    // The normal automatic batch action selects a complete entry. The
    // series action intentionally iterates individual wanted episodes.
    let report = ryokan::handlers::library::search::search_batch_releases(
        axum::extract::State(state.clone()),
        axum::extract::Path(sid),
        axum::extract::Query(AutoSearchQuery::default()),
    )
    .await
    .unwrap()
    .0;
    assert_eq!(report.grabbed.len(), 1, "{}", dump_logs(&state.db).await);
    saved(&state, &source, &episodes).await;
    finish_after_restart(&state, &client).await;
    let videos = structural_season_numbering::library_videos(&temp.path().join("library"));
    assert_eq!(videos.len(), 12, "{}", dump_logs(&state.db).await);
    assert_eq!(
        episode_tags::get_for_series(&state.db, sid)
            .await
            .unwrap()
            .len(),
        12
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
    unset_nyaa_base();
}

#[tokio::test]
async fn automatic_source_numbering_requested_entry_only_narrows_a_global_domain() {
    let _gate = ENV_LOCK.lock().await;
    for (source, requests) in [
        (dr_source(), vec![(172019, 12, 12), (189117, 12, 24)]),
        (lagoon_source(), vec![(889, 3, 3), (1519, 3, 15)]),
    ] {
        let server = MockServer::start().await;
        serve(
            &server,
            &source,
            Some(published_page(&source, &source.hash, &source.files)),
        )
        .await;
        let mut domains = Vec::new();
        for (target, episode, raw) in requests {
            let (_temp, state, sid, client) = fixture(&source, target, &[episode], &[raw]).await;
            assert_eq!(
                search(&state, sid, episode).await,
                1,
                "target={target}; {}",
                dump_logs(&state.db).await
            );
            let mapping = saved(&state, &source, &[episode]).await;
            let proof = mapping.bound_source().unwrap();
            domains.push(proof.domain.clone());
            assert_eq!(proof.selected_files[0].name, source.files[raw - 1]);
            assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
        }
        assert_eq!(
            domains[0], domains[1],
            "requested ownership cannot choose a different global source namespace"
        );
    }
    unset_nyaa_base();
}

#[tokio::test]
async fn automatic_source_numbering_solo_twelve_cannot_use_the_requested_entry_as_evidence() {
    let _gate = ENV_LOCK.lock().await;
    let mut source = dr_source();
    source.hash = "ba76bb6884e0da99f8cfbcbdf098781f385983e8".into();
    source.view = 1953036;
    source.title="[Erai-raws] Dr. Stone: Science Future - 12 [1080p CR WEBRip HEVC EAC3][MultiSub][9D591A30]".into();
    source.files=vec!["[Erai-raws] Dr Stone - Science Future - 12 [1080p CR WEBRip HEVC EAC3][MultiSub][9D591A30].mkv".into()];
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    for target in [172019, 189117] {
        let (_temp, state, sid, client) = fixture(&source, target, &[12], &[1]).await;
        assert_eq!(
            search(&state, sid, 12).await,
            0,
            "target={target}; {}",
            dump_logs(&state.db).await
        );
        assert_eq!(client.adds.load(Ordering::SeqCst), 0);
        assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
        assert!(
            grabbed_torrents::get_all_pending(&state.db)
                .await
                .unwrap()
                .is_empty()
        );
    }
    unset_nyaa_base();
}

#[tokio::test]
async fn automatic_source_numbering_unavailable_or_mismatched_publication_never_adds() {
    let _gate = ENV_LOCK.lock().await;
    let source = lagoon_source();
    for page in [
        None,
        Some(published_page(&source, &"f".repeat(40), &source.files)),
    ] {
        let server = MockServer::start().await;
        serve(&server, &source, page).await;
        let (_temp, state, sid, client) = fixture(&source, 1519, &[3], &[15]).await;
        assert_eq!(
            search(&state, sid, 3).await,
            0,
            "{}",
            dump_logs(&state.db).await
        );
        assert_eq!(client.adds.load(Ordering::SeqCst), 0);
        assert!(
            grabbed_torrents::get_all_pending(&state.db)
                .await
                .unwrap()
                .is_empty()
        );
    }
    unset_nyaa_base();
}

#[tokio::test]
async fn automatic_source_numbering_changed_selected_or_unselected_manifest_never_resumes() {
    let _gate = ENV_LOCK.lock().await;
    let source = lagoon_source();
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    for index in [0, 14] {
        let (_temp, state, sid, client) = fixture(&source, 1519, &[3], &[15]).await;
        client.files.lock().unwrap()[index].name = "Foreign Show - 15.mkv".into();
        let result = auto_search_episode(
            axum::extract::State(state.clone()),
            axum::extract::Path((sid, 3)),
            axum::extract::Query(AutoSearchQuery::default()),
        )
        .await;
        match result {
            Err((status, reason)) => {
                assert_eq!(
                    status,
                    axum::http::StatusCode::BAD_GATEWAY,
                    "index={index}; {reason}"
                );
                assert!(!reason.is_empty());
            }
            Ok(report) => panic!(
                "changed actual manifest must return a held error, index={index}, grabbed={}; {}",
                report.0.grabbed.len(),
                dump_logs(&state.db).await
            ),
        }
        assert_eq!(
            client.adds.load(Ordering::SeqCst),
            1,
            "this control must reach strict client readback"
        );
        assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
        assert!(client.paused.load(Ordering::SeqCst));
        assert!(
            grabbed_torrents::get_all_pending(&state.db)
                .await
                .unwrap()
                .is_empty()
        );
    }
    unset_nyaa_base();
}

#[tokio::test]
async fn automatic_source_numbering_failed_record_keeps_new_metadata_job_paused() {
    let _gate = ENV_LOCK.lock().await;
    let source = lagoon_source();
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    let (_temp, state, sid, client) = fixture(&source, 1519, &[3], &[15]).await;
    sqlx::query("CREATE TRIGGER reject_automatic_source BEFORE INSERT ON grabbed_torrents BEGIN SELECT RAISE(ABORT,'test durable automatic record failure'); END").execute(&state.db).await.unwrap();
    assert_eq!(
        search(&state, sid, 3).await,
        0,
        "{}",
        dump_logs(&state.db).await
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
    assert!(client.paused.load(Ordering::SeqCst));
    assert!(
        grabbed_torrents::get_all_pending(&state.db)
            .await
            .unwrap()
            .is_empty()
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn automatic_source_numbering_changed_completed_manifest_preserves_existing_media() {
    let _gate = ENV_LOCK.lock().await;
    let source = lagoon_source();
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    let (temp, state, sid, client) = fixture(&source, 1519, &[3], &[15]).await;
    assert_eq!(
        search(&state, sid, 3).await,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    let mapping = saved(&state, &source, &[3]).await;
    let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id=?")
        .bind(sid)
        .fetch_one(&state.db)
        .await
        .unwrap();
    let old = temp
        .path()
        .join("library")
        .join(folder)
        .join("Season 01/Black Lagoon - S01E03 [720p WEB] [Old].mkv");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    std::fs::write(&old, b"protected original").unwrap();
    client.files.lock().unwrap()[14].name = "Foreign Show - 15.mkv".into();
    finish_after_restart(&state, &client).await;
    assert_eq!(std::fs::read(&old).unwrap(), b"protected original");
    assert_eq!(
        structural_season_numbering::library_videos(&temp.path().join("library")).len(),
        1
    );
    let grab_id: i64 = sqlx::query_scalar("SELECT id FROM grabbed_torrents WHERE hash=?")
        .bind(&source.hash)
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(
        grabbed_torrents::get_release_mapping(&state.db, grab_id)
            .await
            .unwrap()
            .unwrap(),
        mapping,
        "a held completed manifest cannot rewrite its durable proof"
    );
    let imported: i64 =
        sqlx::query_scalar("SELECT count(*) FROM grabbed_torrents WHERE state='imported'")
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(imported, 0);
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    unset_nyaa_base();
}

#[tokio::test]
async fn automatic_source_numbering_daily_upgrade_narrows_the_pack_and_stops_at_target() {
    let _gate = ENV_LOCK.lock().await;
    let source = lagoon_source();
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    for already_at_target in [false, true] {
        let (temp, state, sid, client) = fixture(&source, 1519, &[3], &[15]).await;
        let mut cfg = ryokan::models::config::get_config(&state.db)
            .await
            .unwrap()
            .unwrap();
        cfg.upgrade_search_enabled = true;
        cfg.media_requirements_enabled = true;
        cfg.minimum_resolution = "720".into();
        cfg.target_resolution = "1080".into();
        cfg.required_subtitle_languages = "en".into();
        cfg.minimum_subtitle_check = true;
        cfg.target_subtitle_check = true;
        ryokan::models::config::save_config(&state.db, &cfg)
            .await
            .unwrap();
        sqlx::query("UPDATE series SET allow_upgrades=1,monitor_mode='future' WHERE id=?")
            .bind(sid)
            .execute(&state.db)
            .await
            .unwrap();
        let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id=?")
            .bind(sid)
            .fetch_one(&state.db)
            .await
            .unwrap();
        let old = temp
            .path()
            .join("library")
            .join(folder)
            .join("Season 01/Black Lagoon - S01E03 [1080p BluRay] [Old].mkv");
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, b"existing complete episode").unwrap();
        let canonical = std::fs::canonicalize(&old).unwrap();
        let identity = ryokan::services::media_info::FileIdentity::from_metadata(
            &std::fs::metadata(&canonical).unwrap(),
        )
        .unwrap();
        ryokan::models::media_probe_cache::upsert_identified(&state.db,canonical.to_str().unwrap(),&identity.cache_key(),identity.size as i64,&serde_json::json!({"format":{"duration":"1400"},"streams":[{"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},{"index":1,"codec_type":"subtitle","codec_name":"ass","tags":{"language":if already_at_target {"eng"} else {"deu"},"title":"Full subtitles"},"disposition":{"forced":0}}]}).to_string()).await;
        let result = ryokan::services::upgrade::run_once(&state).await.unwrap();
        assert_eq!(
            result.upgrades_grabbed,
            usize::from(!already_at_target),
            "target_met={already_at_target}; {}",
            dump_logs(&state.db).await
        );
        assert_eq!(
            client.adds.load(Ordering::SeqCst),
            usize::from(!already_at_target)
        );
        assert_eq!(
            client.resumes.load(Ordering::SeqCst),
            usize::from(!already_at_target)
        );
        assert_eq!(std::fs::read(&old).unwrap(), b"existing complete episode");
        if !already_at_target {
            saved(&state, &source, &[3]).await;
        }
    }
    unset_nyaa_base();
}

#[tokio::test]
async fn daily_upgrade_verifies_a_complete_relative_pack_and_limits_selection() {
    assert_scoped_daily_upgrade(None, UpgradePack::Available).await;
}

#[tokio::test]
async fn daily_upgrade_retries_waiting_pack_metadata_on_a_later_scan() {
    assert_scoped_daily_upgrade(None, UpgradePack::MetadataTimeout).await;
}

#[tokio::test]
async fn daily_upgrade_skips_occupied_pack_and_verifies_only_needed_files_from_next_pack() {
    assert_scoped_daily_upgrade(None, UpgradePack::OccupiedFirst).await;
}

#[tokio::test]
async fn daily_upgrade_holds_occupied_pack_once_when_no_alternative_exists() {
    assert_scoped_daily_upgrade(None, UpgradePack::OccupiedOnly).await;
}

#[tokio::test]
async fn daily_upgrade_never_retries_a_new_pack_with_unconfirmed_priorities_as_occupied() {
    assert_scoped_daily_upgrade(None, UpgradePack::Unconfirmed).await;
}

#[tokio::test]
async fn daily_upgrade_verifies_continuous_pack_from_provider_episode_titles() {
    assert_scoped_daily_upgrade(
        Some(["Last Light", "Pilot’s Promise", "A Long Way", "Arrival"]),
        UpgradePack::Available,
    )
    .await;
}

#[derive(Clone, Copy, PartialEq)]
enum UpgradePack {
    Available,
    MetadataTimeout,
    OccupiedFirst,
    OccupiedOnly,
    Unconfirmed,
}

async fn assert_scoped_daily_upgrade(names: Option<[&str; 4]>, scenario: UpgradePack) {
    let metadata_timeout = scenario == UpgradePack::MetadataTimeout;
    let _gate = ENV_LOCK.lock().await;
    let owner = 99_834;
    let title = if names.is_some() {
        "Lunar Couriers Part 2"
    } else {
        "Lunar Couriers R2"
    };
    let file_names = names.map_or_else(
        || {
            (1..=4)
                .map(|ep| format!("[Fixture] {title} - {ep:02} [1080p].mkv"))
                .chain(std::iter::once("release-notes.txt".into()))
                .collect()
        },
        |names| {
            names
                .into_iter()
                .enumerate()
                .map(|(ep, name)| {
                    format!(
                        "S01P02/S01E{:02} - {} [0A1B2C3D].mkv",
                        ep + 5,
                        name.replace('’', "`")
                    )
                })
                .chain(std::iter::once(
                    "S01P02/S01E09 - A Side Story [OVA].mkv".into(),
                ))
                .collect()
        },
    );
    let source = Source {
        hash: "1212121212121212121212121212121212121212".into(),
        view: 99_834,
        title: if names.is_some() {
            format!("[Fixture] Lunar Couriers Season 1 Part 02 ({title}) [1080p] [Batch]")
        } else {
            format!("[Fixture] {title} - 01 ~ 04 [1080p] [Multiple Subtitle]")
        },
        files: file_names,
        entries: vec![
            (99_833, "Lunar Couriers".into(), 4, 0),
            (owner, title.into(), 4, 4),
        ],
        root: owner,
        description: "Full season with selectable subtitles",
    };
    let server = MockServer::start().await;
    let occupied = matches!(
        scenario,
        UpgradePack::OccupiedFirst | UpgradePack::OccupiedOnly
    );
    let mut first = source.clone();
    first.hash = "8383838383838383838383838383838383838383".into();
    first.view += 1;
    first.title = format!("[Fixture] {title} - 01 ~ 04 [BD Remux 1080p] [Batch]");
    let unconfirmed = scenario == UpgradePack::Unconfirmed;
    let (temp, state, sid, client) = fixture(
        if unconfirmed { &first } else { &source },
        owner,
        &[1, 3],
        &[1, 3],
    )
    .await;
    if occupied || unconfirmed {
        existing_bound_sources::serve_candidates(
            &server,
            &first,
            (scenario != UpgradePack::OccupiedOnly).then_some(&source),
        )
        .await;
        if occupied {
            // A stopped job with no Ryokan ownership. Every file is still selected.
            let mut item = client.item.lock().unwrap().clone();
            item.hash = first.hash.clone();
            item.name = first.title.clone();
            *client.occupied.lock().unwrap() = Some((item, client.files.lock().unwrap().clone()));
        } else {
            client.ignore_priority.store(true, Ordering::SeqCst);
        }
    } else {
        serve(
            &server,
            &source,
            Some(published_page(&source, &source.hash, &source.files)),
        )
        .await;
    }
    let mut config = ryokan::models::config::get_config(&state.db)
        .await
        .unwrap()
        .unwrap();
    config.media_requirements_enabled = true;
    config.minimum_resolution = "720".into();
    config.target_resolution = "1080".into();
    config.required_audio_languages = "ja".into();
    config.required_subtitle_languages = "en".into();
    config.minimum_subtitle_check = true;
    config.target_subtitle_check = true;
    ryokan::models::config::save_config(&state.db, &config)
        .await
        .unwrap();
    let folder: String =
        sqlx::query_scalar("UPDATE series SET allow_upgrades=1 WHERE id=? RETURNING folder_name")
            .bind(sid)
            .fetch_one(&state.db)
            .await
            .unwrap();
    let probe = |sub: &str| {
        serde_json::json!({"format":{"duration":"1440"},"streams":[
            {"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},
            {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}},
            {"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":sub,"title":"Full subtitles"},"disposition":{"forced":0}}
        ]})
    };
    let originals: Vec<_> = (1..=3)
        .map(|ep| {
            temp.path().join("library").join(&folder).join(format!(
                "Season 01/{title} - S01E{ep:02} [1080p BluRay] [Old].mkv"
            ))
        })
        .collect();
    for (index, path) in originals.iter().enumerate() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"existing file").unwrap();
        seed_probe(&state, path, &probe(if index == 1 { "eng" } else { "deu" })).await;
    }
    let old_grab: i64 = sqlx::query_scalar(
        "INSERT INTO grabbed_torrents(hash,torrent_name,series_id,episode_numbers,state,is_batch,download_client_id)
         VALUES('aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa','Existing pack',?,'[1,2,3]','imported',1,1) RETURNING id",
    )
    .bind(sid)
    .fetch_one(&state.db)
    .await
    .unwrap();
    if let Some(names) = names {
        use ryokan::models::local_metadata::{
            CachedEpisodeMetadata, replace_episode_metadata_for_provider,
        };
        *client.proof_origin.lock().unwrap() = ProofOrigin::AutomaticNamedPack;
        ryokan::services::anibridge::seed_tmdb_episode_spans_for_tests(&[
            (99_832, 1, 1, 4, 99_833, 1),
            (99_832, 1, 5, 8, owner, 1),
        ])
        .await;
        let titles: Vec<_> = names
            .into_iter()
            .enumerate()
            .map(|(index, title)| CachedEpisodeMetadata {
                episode_number: index as i32 + 1,
                title: title.into(),
                title_english: title.into(),
                title_romaji: String::new(),
                title_native: String::new(),
                aired: String::new(),
                source: "jikan".into(),
            })
            .collect();
        let mut mismatched = titles.clone();
        mismatched[1].title = "Another episode".into();
        mismatched[1].title_english.clear();
        replace_episode_metadata_for_provider(&state.db, owner, &mismatched)
            .await
            .unwrap();
        let held = ryokan::services::upgrade::run_once(&state).await.unwrap();
        assert_eq!(
            held.upgrades_grabbed, 0,
            "an unselected file must still match its provider title"
        );
        assert_eq!(client.adds.load(Ordering::SeqCst), 0);
        replace_episode_metadata_for_provider(&state.db, owner, &titles)
            .await
            .unwrap();
    }
    if metadata_timeout {
        client.metadata_unavailable.store(true, Ordering::SeqCst);
        let held = ryokan::services::upgrade::run_once(&state).await.unwrap();
        assert_eq!(held.upgrades_grabbed, 0);
        assert_eq!(client.adds.load(Ordering::SeqCst), 1);
        assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
        let outcomes: Vec<(i32, String)> = sqlx::query_as(
            "SELECT episode,outcome FROM episode_upgrade_outcomes WHERE series_id=? ORDER BY episode",
        )
        .bind(sid)
        .fetch_all(&state.db)
        .await
        .unwrap();
        assert_eq!(
            outcomes,
            [
                (1, "source_metadata_retry".into()),
                (3, "source_metadata_retry".into())
            ]
        );
        client.metadata_unavailable.store(false, Ordering::SeqCst);
    }
    let summary = ryokan::services::upgrade::run_once(&state).await.unwrap();
    assert_eq!(summary.episodes_checked, 2);
    if occupied {
        assert_eq!(
            client.occupied_reads.load(Ordering::SeqCst),
            1,
            "{}",
            dump_logs(&state.db).await
        );
        assert!(
            client
                .get_files(&first.hash)
                .await
                .unwrap()
                .iter()
                .all(|file| file.wanted)
        );
        assert!(
            !sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM grabbed_torrents WHERE hash=?)"
            )
            .bind(&first.hash)
            .fetch_one(&state.db)
            .await
            .unwrap()
        );
        assert!(!dump_logs(&state.db).await.contains("Upgrade grab failed"));
    }
    if scenario == UpgradePack::OccupiedOnly || unconfirmed {
        assert_eq!(summary.upgrades_grabbed, 0);
        assert_eq!(client.adds.load(Ordering::SeqCst), usize::from(unconfirmed));
        assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
        assert!(client.paused.load(Ordering::SeqCst));
        assert!(
            grabbed_torrents::get_all_pending(&state.db)
                .await
                .unwrap()
                .is_empty()
        );
        let outcomes: Vec<String> = sqlx::query_scalar(
            "SELECT outcome FROM episode_upgrade_outcomes WHERE series_id=? ORDER BY episode",
        )
        .bind(sid)
        .fetch_all(&state.db)
        .await
        .unwrap();
        let expected = if unconfirmed {
            "source_hold"
        } else {
            "pack_occupied"
        };
        assert_eq!(outcomes, [expected, expected]);
        assert!(originals.iter().all(|file| file.exists()));
        unset_nyaa_base();
        return;
    }
    assert_eq!(
        summary.upgrades_grabbed,
        1,
        "{}",
        dump_logs(&state.db).await
    );
    assert_eq!(
        client.adds.load(Ordering::SeqCst),
        1 + usize::from(metadata_timeout)
    );
    assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
    let mapping = if names.is_some() {
        let mapping = pending_mapping(&state, &[1, 3]).await;
        let proof = mapping.bound_source().unwrap();
        assert_eq!(proof.origin().unwrap(), ProofOrigin::AutomaticNamedPack);
        assert_eq!(proof.published_files.len(), source.files.len());
        assert_eq!(
            mapping.resolve_bound_file(&source.files[2]).unwrap().first,
            3
        );
        mapping
    } else {
        saved(&state, &source, &[1, 3]).await
    };
    let wrong_selection: Vec<_> = source
        .files
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), [0, 2, 4].contains(&index)))
        .collect();
    assert!(
        mapping
            .validate_bound_files(&source.hash, &wrong_selection)
            .is_err()
    );
    for (index, path) in complete_wanted_files(&client).iter().enumerate() {
        seed_probe(&state, path, &probe(if index == 0 { "eng" } else { "deu" })).await;
    }
    ryokan::services::post_processing::run_once(&state).await;
    assert!(!originals[0].exists(), "{}", dump_logs(&state.db).await);
    assert_eq!(std::fs::read(&originals[1]).unwrap(), b"existing file");
    assert_eq!(std::fs::read(&originals[2]).unwrap(), b"existing file");
    if names.is_some() {
        let verification: String =
            sqlx::query_scalar("SELECT verification FROM grabbed_torrents WHERE hash=?")
                .bind(&source.hash)
                .fetch_one(&state.db)
                .await
                .unwrap();
        assert_eq!(verification, "verified");
    }
    let retained_state: String =
        sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id=?")
            .bind(old_grab)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(retained_state, "imported");
    let coverage: String =
        sqlx::query_scalar("SELECT imported_episode_coverage FROM grabbed_torrents WHERE hash=?")
            .bind(&source.hash)
            .fetch_one(&state.db)
            .await
            .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&coverage).unwrap(),
        serde_json::json!({sid.to_string():[1]})
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn daily_upgrades_share_batch_queries_across_below_target_episodes() {
    let _gate = ENV_LOCK.lock().await;
    let title = "Code Geass: Lelouch of the Rebellion R2";
    let source = Source {
        hash: String::new(),
        view: 0,
        title: title.into(),
        files: Vec::new(),
        entries: vec![(2904, title.into(), 25, 0)],
        root: 2904,
        description: "",
    };
    let episodes = [1, 2, 3];
    let (temp, state, sid, _) = fixture(&source, 2904, &episodes, &[]).await;
    let mut config = ryokan::models::config::get_config(&state.db)
        .await
        .unwrap()
        .unwrap();
    config.media_requirements_enabled = true;
    config.minimum_resolution = "720".into();
    config.target_resolution = "1080".into();
    config.required_audio_languages = "ja".into();
    config.required_subtitle_languages = "en".into();
    config.minimum_subtitle_check = true;
    config.target_subtitle_check = true;
    config.allow_non_english = false;
    ryokan::models::config::save_config(&state.db, &config)
        .await
        .unwrap();
    let folder: String =
        sqlx::query_scalar("UPDATE series SET allow_upgrades=1 WHERE id=? RETURNING folder_name")
            .bind(sid)
            .fetch_one(&state.db)
            .await
            .unwrap();
    for episode in episodes {
        let path = temp.path().join("library").join(&folder).join(format!(
            "Season 01/Code Geass R2 - S01E{episode:02} [1080p BluRay].mkv"
        ));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"fixture").unwrap();
        seed_probe(
            &state,
            &path,
            &serde_json::json!({"streams":[
                {"index":0,"codec_type":"video","codec_name":"h264","width":1920,"height":1080},
                {"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":"jpn"}}
            ]}),
        )
        .await;
    }

    let server = MockServer::start().await;
    let failed_query = Arc::new(std::sync::Mutex::new(None::<String>));
    let observed_failure = Arc::clone(&failed_query);
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(move |request: &wiremock::Request| {
            let mut first_failure = observed_failure.lock().unwrap();
            if first_failure.is_none()
                && let Some((_, query)) = request
                    .url
                    .query_pairs()
                    .find(|(key, query)| key == "q" && query.ends_with(" batch"))
            {
                *first_failure = Some(query.into_owned());
                return ResponseTemplate::new(503);
            }
            ResponseTemplate::new(200).set_body_string(nyaa_results_page(""))
        })
        .mount(&server)
        .await;
    set_nyaa_base(&server.uri());
    let summary = ryokan::services::upgrade::run_once(&state).await.unwrap();
    unset_nyaa_base();
    assert_eq!(summary.episodes_checked, episodes.len());
    assert_eq!(summary.upgrades_grabbed, 0);
    let batch_queries: Vec<_> = server
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|request| {
            request
                .url
                .query_pairs()
                .find(|(key, _)| key == "q")
                .map(|(_, value)| value.into_owned())
        })
        .filter(|query| query.ends_with(" batch") || query.ends_with(" complete"))
        .collect();
    let failed_query = failed_query.lock().unwrap().clone().unwrap();
    let mut counts = std::collections::HashMap::new();
    for query in batch_queries {
        *counts.entry(query).or_insert(0) += 1;
    }
    assert_eq!(counts.remove(&failed_query), Some(2));
    assert!(
        !counts.is_empty(),
        "expected other successful batch queries"
    );
    assert!(counts.values().all(|&count| count == 1));
}

async fn rss_source_setup(
    state: &AppState,
    server: &MockServer,
    source: &Source,
    sole_tracked_owner: Option<i64>,
) {
    // Metadata evidence survives independently of what is tracked. Removing
    // library rows must not make the requested owner choose the source root.
    for (id, title, count, _) in &source.entries {
        let mut detail = detail_for(*id, title);
        detail.episodes = Some(*count);
        ryokan::models::metadata_cache::upsert_provider(&state.db, *id, None, &detail)
            .await
            .unwrap();
    }
    if let Some(owner) = sole_tracked_owner {
        sqlx::query("DELETE FROM series WHERE anilist_id<>?")
            .bind(owner)
            .execute(&state.db)
            .await
            .unwrap();
        let owners: Vec<i64> = sqlx::query_scalar("SELECT anilist_id FROM series")
            .fetch_all(&state.db)
            .await
            .unwrap();
        assert_eq!(owners, [owner]);
    }
    let mut cfg = ryokan::models::config::get_config(&state.db)
        .await
        .unwrap()
        .unwrap();
    cfg.rss_master_enabled = true;
    cfg.rss_enabled = false; // Only the mocked explicit feed is polled.
    ryokan::models::config::save_config(&state.db, &cfg)
        .await
        .unwrap();
    let feed = format!(
        "<rss version=\"2.0\" xmlns:nyaa=\"https://nyaa.si/xmlns/nyaa\"><channel><title>Automatic source proof</title><item><title>{}</title><guid>automatic-source-{}</guid><link>{}/view/{}</link><nyaa:magneturi>magnet:?xt=urn:btih:{}</nyaa:magneturi><nyaa:infohash>{}</nyaa:infohash><nyaa:seeders>30</nyaa:seeders></item></channel></rss>",
        escape(&source.title),
        source.hash,
        server.uri(),
        source.view,
        source.hash,
        source.hash
    );
    Mock::given(method("GET"))
        .and(path("/automatic-feed"))
        .respond_with(ResponseTemplate::new(200).set_body_string(feed))
        .mount(server)
        .await;
    let url = format!("{}/automatic-feed", server.uri());
    ryokan::models::direct_rss_feeds::insert(
        &state.db,
        ryokan::models::direct_rss_feeds::DirectRssFeedForm {
            name: "Automatic source proof",
            url: &url,
            enabled: true,
            download_client_id: None,
            request_timeout_secs: None,
        },
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn automatic_source_numbering_rss_selects_unique_tracked_owner_without_review() {
    let _gate = ENV_LOCK.lock().await;
    let source = lagoon_source();
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    let episodes: Vec<_> = (1..=12).collect();
    let raw: Vec<_> = (13..=24).collect();
    let (_temp, state, _sid, client) = fixture(&source, 1519, &episodes, &raw).await;
    rss_source_setup(&state, &server, &source, Some(1519)).await;
    client.files.lock().unwrap().reverse();
    let result = ryokan::services::rss::sync_once(&state, "scheduled")
        .await
        .unwrap();
    assert_eq!(result.items_seen, 1, "{}", dump_logs(&state.db).await);
    assert_eq!(result.grabbed, 1, "{}", dump_logs(&state.db).await);
    let mapping = saved(&state, &source, &episodes).await;
    assert_eq!(mapping.bound_source().unwrap().selected_files.len(), 12);
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
    unset_nyaa_base();
}

#[tokio::test]
async fn automatic_source_numbering_rss_solo_twelve_holds_even_with_one_tracked_owner() {
    let _gate = ENV_LOCK.lock().await;
    let mut source = dr_source();
    source.hash = "ba76bb6884e0da99f8cfbcbdf098781f385983e8".into();
    source.view = 1953036;
    source.title = "[Erai-raws] Dr. Stone: Science Future - 12 [1080p CR WEBRip HEVC EAC3][MultiSub][9D591A30]".into();
    source.files = vec!["[Erai-raws] Dr Stone - Science Future - 12 [1080p CR WEBRip HEVC EAC3][MultiSub][9D591A30].mkv".into()];
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    let (_temp, state, _sid, client) = fixture(&source, 172019, &[12], &[1]).await;
    rss_source_setup(&state, &server, &source, Some(172019)).await;
    let result = ryokan::services::rss::sync_once(&state, "scheduled")
        .await
        .unwrap();
    assert_eq!(result.items_seen, 1, "{}", dump_logs(&state.db).await);
    assert_eq!(result.grabbed, 0, "{}", dump_logs(&state.db).await);
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);
    assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
    assert!(
        grabbed_torrents::get_all_pending(&state.db)
            .await
            .unwrap()
            .is_empty()
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn automatic_source_numbering_rss_multiple_tracked_owners_hold_without_arbitrary_choice() {
    let _gate = ENV_LOCK.lock().await;
    let source = lagoon_source();
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    let episodes: Vec<_> = (1..=12).collect();
    let raw: Vec<_> = (13..=24).collect();
    let (_temp, state, _sid, client) = fixture(&source, 1519, &episodes, &raw).await;
    rss_source_setup(&state, &server, &source, None).await;
    let owners: i64 = sqlx::query_scalar("SELECT count(*) FROM series")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(owners, 2);
    let result = ryokan::services::rss::sync_once(&state, "scheduled")
        .await
        .unwrap();
    assert_eq!(result.items_seen, 1, "{}", dump_logs(&state.db).await);
    assert_eq!(result.grabbed, 0, "{}", dump_logs(&state.db).await);
    assert_eq!(client.adds.load(Ordering::SeqCst), 0);
    assert_eq!(client.resumes.load(Ordering::SeqCst), 0);
    assert!(
        grabbed_torrents::get_all_pending(&state.db)
            .await
            .unwrap()
            .is_empty()
    );
    unset_nyaa_base();
}

#[tokio::test]
async fn automatic_source_numbering_rss_narrows_unique_global_pack_to_monitored_episode_three() {
    let _gate = ENV_LOCK.lock().await;
    let source = lagoon_source();
    let server = MockServer::start().await;
    serve(
        &server,
        &source,
        Some(published_page(&source, &source.hash, &source.files)),
    )
    .await;
    let (_temp, state, sid, client) = fixture(&source, 1519, &[3], &[15]).await;
    rss_source_setup(&state, &server, &source, Some(1519)).await;
    for episode in 1..=12 {
        ryokan::models::monitoring::set_episode_monitored(&state.db, sid, episode, episode == 3)
            .await
            .unwrap();
    }
    let monitored = ryokan::models::monitoring::get_monitored_episode_numbers(&state.db, sid)
        .await
        .unwrap();
    assert_eq!(monitored, [3]);
    let result = ryokan::services::rss::sync_once(&state, "scheduled")
        .await
        .unwrap();
    assert_eq!(result.items_seen, 1, "{}", dump_logs(&state.db).await);
    assert_eq!(result.grabbed, 1, "{}", dump_logs(&state.db).await);
    let mapping = saved(&state, &source, &[3]).await;
    let proof = mapping.bound_source().unwrap();
    assert_eq!(proof.selected_files.len(), 1);
    assert_eq!(proof.selected_files[0].name, source.files[14]);
    assert_eq!(proof.selected_files[0].source_first, 15);
    assert_eq!(proof.selected_files[0].target_first, 3);
    let files = client.files.lock().unwrap();
    assert_eq!(files.len(), 29);
    assert_eq!(
        files
            .iter()
            .enumerate()
            .filter_map(|(index, file)| file.wanted.then_some(index))
            .collect::<Vec<_>>(),
        [14],
        "automatic source inference cannot authorize unmonitored files"
    );
    assert_eq!(client.adds.load(Ordering::SeqCst), 1);
    assert_eq!(client.resumes.load(Ordering::SeqCst), 1);
    unset_nyaa_base();
}

#[path = "usenet_mirror.rs"]
mod usenet_mirror;
