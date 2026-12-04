//! A saved torrent pack with no seeds can backfill two episodes through
//! the usual scheduled search and an NZBGet job that only owns those files.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use ryokan::{
    models::download_clients,
    services::{download_client::nzbget::NzbgetClient, indexers, source_numbering},
};
use serde_json::{Value, json};
use std::{collections::HashMap, fs, path::Path};
use wiremock::Request;

const TITLE: &str = "Harbor Lanterns";
const WANTED: [i32; 2] = [2, 4];
const FILE_LENGTH: usize = 4097;

fn pack_fixture() -> (Source, Vec<u8>, Vec<Vec<u8>>) {
    let id = 99039;
    let files: Vec<_> = (1..=4)
        .map(|ep| format!("[Fixture] {TITLE} - {ep:02} [1080p].mkv"))
        .collect();
    let payloads: Vec<_> = (1..=4).map(|byte| vec![byte; FILE_LENGTH]).collect();
    let mut info = b"d5:filesl".to_vec();
    for name in &files {
        info.extend_from_slice(
            format!("d6:lengthi{FILE_LENGTH}e4:pathl{}:{name}ee", name.len()).as_bytes(),
        );
    }
    let all_files: Vec<_> = payloads.iter().flatten().copied().collect();
    let pieces: Vec<_> = all_files
        .chunks(1024)
        .flat_map(|piece| sha1_smol::Sha1::from(piece).digest().bytes())
        .collect();
    info.extend_from_slice(
        format!(
            "e4:name{}:{TITLE}12:piece lengthi1024e6:pieces{}:",
            TITLE.len(),
            pieces.len()
        )
        .as_bytes(),
    );
    info.extend_from_slice(&pieces);
    info.push(b'e');
    let hash = sha1_smol::Sha1::from(&info).digest().to_string();
    let mut torrent = b"d4:info".to_vec();
    torrent.extend(info);
    torrent.push(b'e');
    let source = Source {
        hash,
        view: id as u64,
        title: format!("[Fixture] {TITLE} (01-04) [BD 1080p] [Batch]"),
        files,
        entries: vec![(id, TITLE.into(), 4, 0)],
        root: id,
        description: "Fixture with Japanese audio and English subtitles",
    };
    (source, torrent, payloads)
}

fn nzb(source: &Source) -> String {
    let parity = format!(
        "{}.vol00+01.par2",
        source.files[1].strip_suffix(".mkv").unwrap()
    );
    let names = source
        .files
        .iter()
        .map(String::as_str)
        .chain([parity.as_str(), "other.par2"]);
    let files: String = names.enumerate().map(|(index, name)| {
        format!(r#"<file poster="fixture" date="1700000000" subject="&quot;{name}&quot; yEnc {FILE_LENGTH} (1/1)"><groups><group>alt.test</group></groups><segments><segment bytes="{FILE_LENGTH}" number="1">part{index}@test</segment></segments></file>"#)
    }).collect();
    format!(
        r#"<?xml version="1.0"?><!DOCTYPE nzb PUBLIC "-//newzBin//DTD NZB 1.1//EN" "http://www.newzbin.com/DTD/nzb/nzb-1.1.dtd"><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">{files}</nzb>"#
    )
}

#[derive(Default)]
struct NzbDaemon {
    job: Option<Value>,
    selection: Vec<String>,
    calls: Vec<String>,
    native_id: i64,
}

impl NzbDaemon {
    fn rpc(&mut self, request: &Request) -> ResponseTemplate {
        let body: Value = request.body_json().unwrap();
        let params = &body["params"];
        let method = body["method"].as_str().unwrap();
        self.calls.push(method.into());
        let result = match method {
            "listgroups" => match self
                .job
                .as_ref()
                .filter(|j| !j["Status"].as_str().unwrap().contains('/'))
            {
                Some(job) => json!([job]),
                None => json!([]),
            },
            "history" => match self
                .job
                .as_ref()
                .filter(|j| j["Status"].as_str().unwrap().contains('/'))
            {
                Some(job) => json!([job]),
                None => json!([]),
            },
            "append" => {
                assert!(self.job.is_none(), "the fallback must queue only one job");
                assert_eq!(params[5], true, "the job must start paused");
                let body = STANDARD.decode(params[1].as_str().unwrap()).unwrap();
                let doc = roxmltree::Document::parse(std::str::from_utf8(&body).unwrap()).unwrap();
                self.selection = doc
                    .root_element()
                    .children()
                    .filter_map(|n| {
                        n.attribute("subject")
                            .map(|s| s.split('"').nth(1).unwrap().to_string())
                    })
                    .collect();
                let name = params[0].as_str().unwrap().strip_suffix(".nzb").unwrap();
                self.job = Some(json!({
                    "NZBID": self.native_id,
                    "NZBName": name,
                    "Kind": "NZB",
                    "Category": "anime",
                    "DupeKey": params[6],
                    "Status": "PAUSED"
                }));
                json!(self.native_id)
            }
            "editqueue" => {
                assert_eq!(params, &json!(["GroupResume", "", [self.native_id]]));
                let job = self.job.as_mut().unwrap();
                assert_eq!(job["Status"], "PAUSED");
                job["Status"] = json!("QUEUED");
                json!(true)
            }
            other => panic!("unexpected NZBGet call {other}"),
        };
        ResponseTemplate::new(200).set_body_json(json!({"result":result,"id":1}))
    }

    fn complete(&mut self, dir: &Path) {
        let job = self.job.as_mut().unwrap();
        assert_eq!(job["Status"], "QUEUED");
        job["Status"] = json!("SUCCESS/ALL");
        job["DestDir"] = json!(dir.to_str().unwrap());
        job["DeleteStatus"] = json!("NONE");
        job["ParStatus"] = json!("NONE");
        job["UnpackStatus"] = json!("NONE");
    }
}

#[rstest::rstest]
#[case::matching("")]
#[case::changed_content("content")]
#[case::wrong_audio("audio")]
#[case::no_selectable_english("subtitles")]
#[case::low_resolution("quality")]
#[tokio::test]
async fn scheduled_usenet_mirror_checks_both_videos_before_placement(#[case] invalid: &str) {
    let _gate = ENV_LOCK.lock().await;
    let (source, metainfo, payloads) = pack_fixture();
    let server = MockServer::start().await;
    set_nyaa_base(&server.uri());
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string(nyaa_results_page(&nyaa_row(
                &source.hash,
                source.view,
                &source.title,
                "4 GiB",
                0,
            ))),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/download/{}.torrent", source.view)))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(metainfo))
        .expect(1)
        .mount(&server)
        .await;
    let mirror = format!("{}/mirror.nzb", server.uri());
    let posting = format!(
        "<rss><channel><item><title>{}</title><guid>fixture-pack</guid><link>{mirror}</link><enclosure url=\"{mirror}\" length=\"4294967296\" type=\"application/x-nzb\"/></item></channel></rss>",
        source.title
    );
    Mock::given(method("GET"))
        .and(path("/indexer/api"))
        .and(query_param("t", "tvsearch"))
        .respond_with(ResponseTemplate::new(200).set_body_string(posting))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/mirror.nzb"))
        .respond_with(ResponseTemplate::new(200).set_body_string(nzb(&source)))
        .expect(1)
        .mount(&server)
        .await;
    let daemon = Arc::new(Mutex::new(NzbDaemon {
        native_id: 17,
        ..Default::default()
    }));
    let rpc = daemon.clone();
    Mock::given(method("POST"))
        .and(path("/jsonrpc"))
        .respond_with(move |request: &Request| rpc.lock().unwrap().rpc(request))
        .mount(&server)
        .await;

    let (temp, mut state, sid, torrent) = fixture(&source, source.root, &WANTED, &[2, 4]).await;
    let proof = source_numbering::prepare_review(
        source_numbering::load_domain(&state.db, source.root)
            .await
            .unwrap(),
        &source.hash,
        &source.files,
        source.root,
    )
    .unwrap()
    .confirm(&source.files)
    .unwrap();
    ryokan::models::source_numbering::save_reviewed(&state.db, &proof)
        .await
        .unwrap();

    sqlx::query(
        "UPDATE config SET rss_master_enabled=1,recent_episode_search_enabled=1,
        media_requirements_enabled=1,minimum_resolution='720',target_resolution='1080',
        required_audio_languages='ja',required_subtitle_languages='en',minimum_subtitle_check=1,
        minimum_torrent_seeders=1,post_processing_mode='hardlink',auto_redownload_failed=0",
    )
    .execute(&state.db)
    .await
    .unwrap();
    ryokan::models::monitoring::set_episode_monitored(&state.db, sid, 3, false)
        .await
        .unwrap();

    let root = temp.path().canonicalize().unwrap();
    let folder: String = sqlx::query_scalar("SELECT folder_name FROM series WHERE id=?")
        .bind(sid)
        .fetch_one(&state.db)
        .await
        .unwrap();
    let season = root.join("library").join(folder).join("Season 01");
    fs::create_dir_all(&season).unwrap();
    let incumbent = season.join(format!("{TITLE} - S01E01.mkv"));
    fs::write(&incumbent, b"existing library file").unwrap();
    let mount = root.join("usenet");
    fs::create_dir(&mount).unwrap();
    let client_id = download_clients::insert(
        &state.db,
        download_clients::DownloadClientForm {
            name: "Fixture NZBGet",
            kind: "nzbget",
            url: &server.uri(),
            username: "test",
            password: "test",
            label: "anime",
            download_path: mount.to_str().unwrap(),
            enabled: true,
            is_default: true,
        },
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO indexers(name,kind,url,download_client_id) VALUES('Fixture Usenet','newznab',?,?)")
        .bind(format!("{}/indexer/api", server.uri())).bind(client_id).execute(&state.db).await.unwrap();
    state.indexers = indexers::rebuild_cache(&state.db).await;
    let nzb = NzbgetClient::new(
        client_id,
        &server.uri(),
        "test",
        "test",
        "anime",
        mount.to_str().unwrap(),
    );
    *state.download_clients.write().await = Arc::new(DownloadClientPool {
        clients: HashMap::from([(client_id, Arc::new(nzb) as Arc<dyn DownloadClient>)]),
        default_torrent_id: None,
        default_usenet_id: Some(client_id),
    });

    let mut turn = ryokan::services::recent_episodes::SearchTurn::default();
    let summary = ryokan::services::recent_episodes::run_once(&state, &mut turn)
        .await
        .unwrap();
    assert!(
        summary.contains("1 queued"),
        "{summary}\n{}",
        dump_logs(&state.db).await
    );
    assert_eq!(torrent.adds.load(Ordering::SeqCst), 0);
    let (job_name, job_key) = {
        let daemon = daemon.lock().unwrap();
        assert_eq!(daemon.calls.iter().filter(|m| *m == "append").count(), 1);
        assert_eq!(daemon.calls.iter().filter(|m| *m == "editqueue").count(), 1);
        assert_eq!(
            daemon.selection,
            [
                source.files[1].clone(),
                source.files[3].clone(),
                format!(
                    "{}.vol00+01.par2",
                    source.files[1].strip_suffix(".mkv").unwrap()
                )
            ]
        );
        let job = daemon.job.as_ref().unwrap();
        (
            job["NZBName"].as_str().unwrap().to_string(),
            job["DupeKey"].as_str().unwrap().to_string(),
        )
    };
    let grabs = grabbed_torrents::get_all_pending(&state.db).await.unwrap();
    assert_eq!(grabs.len(), 1);
    let grab = &grabs[0];
    assert_eq!(grab.episode_numbers, WANTED);
    assert_eq!(grab.hash, job_key);
    assert_eq!(grab.download_client_id, Some(client_id));
    let mapping = grabbed_torrents::get_release_mapping(&state.db, grab.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(mapping.bound_source().unwrap().info_hash, source.hash);

    let job_dir = mount.join(job_name);
    fs::create_dir(&job_dir).unwrap();
    for ep in WANTED {
        let index = (ep - 1) as usize;
        let mut payload = payloads[index].clone();
        let rejected = ep == 4;
        if rejected && invalid == "content" {
            payload[2048] ^= 1;
        }
        let path = job_dir.join(&source.files[index]);
        fs::write(&path, &payload).unwrap();
        let resolution = if rejected && invalid == "quality" {
            (640, 360)
        } else {
            (1920, 1080)
        };
        let audio = if rejected && invalid == "audio" {
            "ger"
        } else {
            "jpn"
        };
        let mut streams = vec![
            json!({"index":0,"codec_type":"video","codec_name":"h264","width":resolution.0,"height":resolution.1}),
            json!({"index":1,"codec_type":"audio","codec_name":"aac","tags":{"language":audio}}),
        ];
        if !rejected || invalid != "subtitles" {
            streams.push(json!({"index":2,"codec_type":"subtitle","codec_name":"ass","tags":{"language":"eng"}}));
        }
        seed_probe(
            &state,
            &path,
            &json!({"streams":streams,"format":{"duration":"1440"}}),
        )
        .await;
        let identity =
            ryokan::services::media_info::FileIdentity::from_metadata(&path.metadata().unwrap())
                .unwrap();
        let dst = season.join(format!("{TITLE} - S01E{ep:02}.mkv"));
        ryokan::models::media_probe_cache::upsert_identified(
            &state.db,
            dst.to_str().unwrap(),
            &identity.cache_key(),
            identity.size as i64,
            &json!({"streams":streams,"format":{"duration":"1440"}}).to_string(),
        )
        .await;
    }
    daemon.lock().unwrap().complete(&job_dir);
    let restarted = build_test_app_state(state.db.clone(), None);
    *restarted.download_clients.write().await = state.download_clients.read().await.clone();
    ryokan::services::post_processing::run_once(&restarted).await;

    assert_eq!(fs::read(&incumbent).unwrap(), b"existing library file");
    let videos = structural_season_numbering::library_videos(&root.join("library"));
    assert_eq!(
        videos.len(),
        if invalid.is_empty() { 3 } else { 1 },
        "{}",
        dump_logs(&state.db).await
    );
    let tags = episode_tags::get_for_series(&state.db, sid).await.unwrap();
    let status: String = sqlx::query_scalar("SELECT state FROM grabbed_torrents WHERE id=?")
        .bind(grab.id)
        .fetch_one(&state.db)
        .await
        .unwrap();
    if invalid.is_empty() {
        assert_eq!(status, "imported");
        for ep in WANTED {
            assert_eq!(tags[&ep].state, "completed");
            assert_eq!(
                fs::read(season.join(format!("{TITLE} - S01E{ep:02}.mkv"))).unwrap(),
                payloads[(ep - 1) as usize]
            );
        }
    } else {
        assert_ne!(status, "imported");
        assert!(job_dir.join(&source.files[1]).is_file());
        assert!(job_dir.join(&source.files[3]).is_file());
    }
    assert!(!tags.contains_key(&3));
    unset_nyaa_base();
}
