use super::*;
use crate::services::download_client::{
    AddOutcome, DownloadFile, DownloadItem, DownloadItemState, SelectiveOutcome,
};
use crate::services::source_numbering::tests::{lagoon_files, lagoon_proof};
use std::sync::Mutex;

#[test]
fn native_range_does_not_discard_tracker_credentials_or_webseeds() {
    let source = "magnet:?xt=urn:btih:7070707070707070707070707070707070707070";
    assert!(hash_only_transport(source, false));
    assert!(!hash_only_transport(source, true));
    let first = format!("{source}&tr=udp://one.test:80/announce");
    assert!(!hash_only_transport(&first, true));
    let multi = format!("{first}&tr=udp://two.test:80/announce");
    assert!(hash_only_transport(&multi, true));
    for field in [
        "tr=https://one.test/key/announce",
        "tr=udp://user@one.test/announce",
        "tr=udp://one.test/announce%3Fkey%3Dsecret",
        "ws=https://seed.test/",
        "xs=https://seed.test/file",
    ] {
        for private in [true, false] {
            assert!(!hash_only_transport(&format!("{multi}&{field}"), private));
        }
    }
}

struct StrictClient {
    files: Mutex<Vec<DownloadFile>>,
    events: Mutex<Vec<&'static str>>,
    added_urls: Mutex<Vec<String>>,
    fail_priority: bool,
    ignore_priority: bool,
    preexisting_on_add: bool,
    existing_hash: Option<String>,
    recoverable_metadata: bool,
    change_selection_on_finish: bool,
    deselect_during_exclude: bool,
}

impl StrictClient {
    fn fixture() -> Self {
        Self {
            files: Mutex::new(
                lagoon_files()
                    .into_iter()
                    .map(|name| DownloadFile {
                        name,
                        size: 100,
                        progress: 0.0,
                        wanted: true,
                    })
                    .collect(),
            ),
            events: Mutex::new(vec![]),
            added_urls: Mutex::new(vec![]),
            fail_priority: false,
            ignore_priority: false,
            preexisting_on_add: false,
            existing_hash: None,
            recoverable_metadata: false,
            change_selection_on_finish: false,
            deselect_during_exclude: false,
        }
    }
    fn events(&self) -> Vec<&'static str> {
        self.events.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl DownloadClient for StrictClient {
    async fn confirms_torrent_absent(&self, _: &str) -> Result<bool, String> {
        Ok(!self.preexisting_on_add)
    }
    async fn add_isolated_pack(
        &self,
        _: &str,
        _: Option<&str>,
    ) -> Result<(AddOutcome, Option<MetadataRecovery>), String> {
        self.events.lock().unwrap().push("isolated add");
        Ok((
            if self.preexisting_on_add {
                AddOutcome::AlreadyPresent
            } else {
                AddOutcome::Added
            },
            None,
        ))
    }
    async fn test(&self) -> Result<String, String> {
        Ok("ok".into())
    }
    async fn add_torrent(&self, _: &str, _: &str) -> Result<AddOutcome, String> {
        panic!("strict source must never use an unpaused whole add")
    }
    async fn add_torrent_with_file_filter(
        &self,
        _: &str,
        _: &str,
        _: &mut (dyn for<'a> FnMut(&'a [String]) -> Option<Vec<usize>> + Send),
    ) -> Result<SelectiveOutcome, String> {
        panic!("strict source must never use legacy optional selection")
    }
    async fn add_torrent_paused(&self, url: &str, _: &str) -> Result<AddOutcome, String> {
        panic!("strict source preparation must not use a legacy paused add: {url}");
    }
    async fn add_torrent_metadata_only(&self, hash: &str) -> Result<AddOutcome, String> {
        self.events.lock().unwrap().push("add paused");
        self.added_urls
            .lock()
            .unwrap()
            .push(format!("magnet:?xt=urn:btih:{hash}"));
        Ok(if self.preexisting_on_add {
            AddOutcome::AlreadyPresent
        } else {
            AddOutcome::Added
        })
    }
    async fn check_recovered_files(
        &self,
        _: &str,
        _: &MetadataRecovery,
        _: Option<&[usize]>,
    ) -> Result<(), String> {
        Ok(())
    }
    async fn finish_torrent_metadata_recovery(
        &self,
        _: &str,
        _: &MetadataRecovery,
    ) -> Result<(), String> {
        self.events.lock().unwrap().push("finish recovery");
        if self.change_selection_on_finish {
            self.files.lock().unwrap()[0].wanted ^= true;
        }
        Ok(())
    }
    async fn recover_torrent_metadata_only(
        &self,
        hash: &str,
        _: &str,
    ) -> Result<Option<MetadataRecovery>, String> {
        assert_eq!(self.existing_hash.as_deref(), Some(hash));
        self.events.lock().unwrap().push("recover metadata");
        if !self.recoverable_metadata {
            return Ok(None);
        }
        let manifest = self
            .files
            .lock()
            .unwrap()
            .iter()
            .map(|f| (f.name.clone(), f.size))
            .collect();
        Ok(Some(MetadataRecovery {
            isolated_path: None,
            marker: "fixture".into(),
            selected: None,
            manifest,
            added_on: 1,
            _permit: std::sync::Arc::new(tokio::sync::Mutex::new(()))
                .lock_owned()
                .await,
        }))
    }
    async fn list_scoped(&self) -> Result<Vec<DownloadItem>, String> {
        Ok(self
            .existing_hash
            .iter()
            .map(|hash| DownloadItem {
                hash: hash.clone(),
                name: "Fixture".into(),
                size: 0,
                progress: 0.0,
                dlspeed: 0,
                state: "stoppedDL".into(),
                category: "anime".into(),
                eta: 0,
                save_path: String::new(),
                content_path: String::new(),
                state_kind: DownloadItemState::Paused,
                seeding_done: false,
            })
            .collect())
    }
    async fn get_files(&self, _: &str) -> Result<Vec<DownloadFile>, String> {
        self.events.lock().unwrap().push("read files");
        Ok(self.files.lock().unwrap().clone())
    }
    async fn pause(&self, _: &str) -> Result<(), String> {
        self.events.lock().unwrap().push("pause");
        Ok(())
    }
    async fn resume(&self, _: &str) -> Result<(), String> {
        self.events.lock().unwrap().push("resume");
        Ok(())
    }
    async fn delete(&self, _: &str, _: bool) -> Result<(), String> {
        panic!("a held source must retain its data")
    }
    async fn set_file_wanted(
        &self,
        _: &str,
        indices: &[usize],
        wanted: bool,
    ) -> Result<(), String> {
        self.events
            .lock()
            .unwrap()
            .push(if wanted { "select" } else { "exclude" });
        if self.fail_priority {
            return Err("priority write failed".into());
        }
        if !self.ignore_priority {
            let mut files = self.files.lock().unwrap();
            for index in indices {
                files[*index].wanted = wanted;
            }
            if self.deselect_during_exclude && !wanted {
                files[1].wanted = false;
            }
        }
        Ok(())
    }
    fn sonarr_impl_name(&self) -> &'static str {
        "QBittorrent"
    }
}

fn mapping() -> ReleaseMapping {
    ReleaseMapping::from_bound_source(&lagoon_proof()).unwrap()
}

fn source_url() -> String {
    format!("magnet:?xt=urn:btih:{}", lagoon_proof().info_hash)
}

#[rstest::rstest]
#[case::recoverable(true, false, false)]
#[case::unowned(false, false, false)]
#[case::edited(true, true, false)]
#[case::changed_while_narrowing(true, false, true)]
#[tokio::test]
async fn missing_backfill_reuses_only_its_owned_empty_attempt(
    #[case] recoverable: bool,
    #[case] edited: bool,
    #[case] deselect_during_exclude: bool,
) {
    use crate::services::source_numbering::{
        DomainEntry,
        automatic::{DomainCandidate, resolve_unique},
        tests::domain,
    };

    let root = 99_838;
    let title = "Harbor Lanterns";
    let hash = "8585858585858585858585858585858585858585";
    let files: Vec<_> = (1..=4)
        .map(|episode| format!("[Fixture] {title} - {episode:02} [1080p].mkv"))
        .collect();
    let candidate = DomainCandidate {
        root_anilist_id: root,
        domain: Ok(domain(
            root,
            title,
            4,
            vec![DomainEntry {
                anilist_id: root,
                title: title.into(),
                format: "TV".into(),
                episodes: Some(4),
                provider_episodes: None,
            }],
        )),
    };
    let proof = resolve_unique(hash, &files, &[root], &[candidate])
        .unwrap()
        .build_proof_for_owner(root, "https://nyaa.si/view/99838")
        .unwrap()
        .unwrap()
        .narrow_to(&[files[1].clone(), files[3].clone()])
        .unwrap();
    let mapping = ReleaseMapping::from_bound_source(&proof)
        .unwrap()
        .into_missing_backfill()
        .unwrap();
    let url = format!("magnet:?xt=urn:btih:{hash}");
    let client = StrictClient {
        existing_hash: Some(hash.into()),
        recoverable_metadata: recoverable,
        deselect_during_exclude,
        files: Mutex::new(
            files
                .into_iter()
                .enumerate()
                .map(|(index, name)| DownloadFile {
                    name,
                    size: 100,
                    progress: 0.0,
                    wanted: !edited || index != 0,
                })
                .collect(),
        ),
        ..StrictClient::fixture()
    };
    let result = add_new_bound(&client, &url, hash, &mapping).await;
    if deselect_during_exclude {
        assert!(result.is_err());
        let events = client.events();
        assert!(events.contains(&"exclude"));
        assert!(
            !events
                .iter()
                .any(|e| matches!(*e, "select" | "resume" | "pause"))
        );
        assert!(!client.files.lock().unwrap()[1].wanted);
        return;
    }
    let prepared = result.unwrap();
    if recoverable && !edited {
        let prepared = prepared.expect("the verified metadata attempt is recoverable");
        assert_eq!(prepared.kept, Some(vec![1, 3]));
        assert!(prepared.newly_added);
        let events = client.events();
        assert!(events.contains(&"exclude"));
        assert!(!events.contains(&"pause") && !events.contains(&"select"));
        assert!(!events.contains(&"add paused") && !events.contains(&"resume"));
        prepared.resume_after_record(&client).await.unwrap();
        assert_eq!(client.events().last(), Some(&"resume"));
    } else {
        assert!(prepared.is_none());
        let expected = if edited {
            vec!["read files"]
        } else {
            vec!["read files", "recover metadata"]
        };
        assert_eq!(client.events(), expected);
    }
}

#[tokio::test]
async fn strict_source_grab_accepts_reordered_manifest_only_after_readback() {
    let client = StrictClient::fixture();
    client.files.lock().unwrap().reverse();
    let mapping = mapping();
    let prepared = add_bound(&client, &source_url(), &lagoon_proof().info_hash, &mapping)
        .await
        .unwrap();
    assert_eq!(prepared.info_hash, lagoon_proof().info_hash);
    assert_eq!(prepared.kept.as_ref().unwrap().len(), 12);
    assert!(prepared.newly_added);
    let events = client.events();
    assert_eq!(
        events,
        [
            "add paused",
            "pause",
            "read files",
            "exclude",
            "select",
            "read files"
        ]
    );
    verify_client_selection(&client, &prepared.info_hash, &mapping)
        .await
        .unwrap();
    assert!(
        !client.events().contains(&"resume"),
        "preparation alone cannot start a download"
    );
    prepared.resume_after_record(&client).await.unwrap();
    assert_eq!(client.events().last(), Some(&"resume"));
}

#[tokio::test]
async fn strict_source_grab_changed_unselected_manifest_cannot_resume_or_set_priorities() {
    let client = StrictClient::fixture();
    client.files.lock().unwrap()[0].name = "changed/unselected.mkv".into();
    assert!(
        add_bound(
            &client,
            &source_url(),
            &lagoon_proof().info_hash,
            &mapping()
        )
        .await
        .is_err()
    );
    let events = client.events();
    assert!(
        !events.contains(&"resume") && !events.contains(&"exclude") && !events.contains(&"select")
    );
    assert_eq!(events.last(), Some(&"pause"));
}

#[tokio::test]
async fn strict_source_grab_priority_error_and_failed_readback_never_resume() {
    for ignore in [false, true] {
        let mut client = StrictClient::fixture();
        client.fail_priority = !ignore;
        client.ignore_priority = ignore;
        assert!(
            add_bound(
                &client,
                &source_url(),
                &lagoon_proof().info_hash,
                &mapping()
            )
            .await
            .is_err()
        );
        assert!(!client.events().contains(&"resume"));
        assert_eq!(client.events().last(), Some(&"pause"));
    }
}

#[tokio::test]
async fn strict_source_grab_wrong_hash_is_rejected_before_any_client_action() {
    let client = StrictClient::fixture();
    assert!(
        add_bound(&client, &source_url(), &"f".repeat(40), &mapping())
            .await
            .is_err()
    );
    assert!(client.events().is_empty());
}

#[tokio::test]
async fn strict_source_grab_magnet_hash_must_match_the_proof_before_any_client_action() {
    let client = StrictClient::fixture();
    let wrong_url = format!("magnet:?xt=urn:btih:{}", "f".repeat(40));
    assert!(
        add_bound(&client, &wrong_url, &lagoon_proof().info_hash, &mapping())
            .await
            .is_err()
    );
    assert!(client.events().is_empty());
}

#[tokio::test]
async fn strict_source_grab_duplicate_add_cannot_change_a_job_missed_by_scoped_list() {
    let mut client = StrictClient::fixture();
    client.preexisting_on_add = true;
    assert!(
        add_bound(
            &client,
            &source_url(),
            &lagoon_proof().info_hash,
            &mapping()
        )
        .await
        .is_err()
    );
    let events = client.events();
    assert!(events.contains(&"add paused"));
    assert!(
        !events.contains(&"pause")
            && !events.contains(&"resume")
            && !events.contains(&"exclude")
            && !events.contains(&"select"),
        "{events:?}"
    );
}

#[tokio::test]
async fn strict_source_grab_http_input_dispatches_only_the_reviewed_hash_magnet() {
    let client = StrictClient::fixture();
    let _prepared = add_bound(
        &client,
        "https://example.test/changed-source.torrent",
        &lagoon_proof().info_hash,
        &mapping(),
    )
    .await
    .unwrap();
    assert_eq!(*client.added_urls.lock().unwrap(), vec![source_url()]);
    assert!(!client.events().contains(&"resume"));
}

#[tokio::test]
async fn strict_source_grab_preexisting_verified_selection_has_no_resume_after_record() {
    let mut client = StrictClient::fixture();
    client.preexisting_on_add = true;
    let proof = lagoon_proof();
    for file in client.files.lock().unwrap().iter_mut() {
        file.wanted = proof
            .selected_files
            .iter()
            .any(|selected| selected.name == file.name);
    }
    let prepared = add_bound(&client, &source_url(), &proof.info_hash, &mapping())
        .await
        .unwrap();
    assert!(!prepared.newly_added);
    prepared.resume_after_record(&client).await.unwrap();
    let events = client.events();
    assert!(
        !events.contains(&"pause")
            && !events.contains(&"resume")
            && !events.contains(&"exclude")
            && !events.contains(&"select"),
        "{events:?}"
    );
}

#[tokio::test]
async fn strict_source_grab_recovery_rechecks_selection_before_resume_and_releases_permit() {
    let permit = std::sync::Arc::new(tokio::sync::Mutex::new(()));
    for changed in [true, false] {
        let mut client = StrictClient::fixture();
        client.change_selection_on_finish = changed;
        let proof = lagoon_proof();
        for file in client.files.lock().unwrap().iter_mut() {
            file.wanted = proof
                .selected_files
                .iter()
                .any(|selected| selected.name == file.name);
        }
        let prepared = PreparedBoundGrab {
            kept: None,
            info_hash: proof.info_hash,
            newly_added: true,
            mapping: mapping(),
            recovery: Some(MetadataRecovery {
                isolated_path: None,
                marker: "fixture".into(),
                selected: None,
                manifest: Vec::new(),
                added_on: 1,
                _permit: permit.clone().lock_owned().await,
            }),
        };

        let result = prepared.resume_after_record(&client).await;
        assert_eq!(result.is_err(), changed);
        let mut expected = vec!["read files", "finish recovery", "read files"];
        if !changed {
            expected.push("resume");
        }
        assert_eq!(client.events(), expected);
        assert!(permit.try_lock().is_err());
        drop(prepared);
        assert!(permit.try_lock().is_ok());
    }
}

#[tokio::test]
async fn retired_ova_pack_can_start_a_separate_tv_upgrade_without_changing_ova_receipts() {
    use crate::models::{
        grabbed_torrents::{retired_pack, source_replay},
        source_numbering,
    };
    use crate::services::download_client::source_guard::SourceGuard;
    use crate::services::source_numbering::{DomainEntry, prepare_review, tests::domain};
    use crate::test_support::{in_memory_pool, seed_series};
    use std::collections::HashSet;
    use std::sync::Arc;

    let db = in_memory_pool().await;
    let tv = seed_series(&db, 202, "Wolf's Rain").await;
    let ova = seed_series(&db, 1023, "Wolf's Rain OVA").await;
    let entry = |id, title: &str, format: &str, count| DomainEntry {
        anilist_id: id,
        title: title.into(),
        format: format.into(),
        episodes: Some(count),
        provider_episodes: Some((1..=count).collect()),
    };
    let scope = domain(
        202,
        "Wolf's Rain",
        26,
        vec![
            entry(202, "Wolf's Rain", "TV", 26),
            entry(1023, "Wolf's Rain OVA", "OVA", 4),
        ],
    );
    let hash = "1234567890123456789012345678901234567890";
    let names: Vec<_> = (1..=30)
        .map(|ep| format!("Wolf's Rain - {ep:02} [1080p].mkv"))
        .collect();
    let proof = |id, slice: &[String]| {
        prepare_review(scope.clone(), hash, &names, id)
            .unwrap()
            .confirm(slice)
            .unwrap()
    };
    let old = proof(1023, &names[26..]);
    let new = proof(202, &names[..26]);
    for p in [&old, &new] {
        source_numbering::save_reviewed(&db, p).await.unwrap();
    }
    let old_mapping =
        serde_json::to_string(&ReleaseMapping::from_bound_source(&old).unwrap()).unwrap();
    let coverage = serde_json::json!({ova.to_string(): [1,2,3,4]}).to_string();
    let client_id:i64=sqlx::query_scalar("INSERT INTO download_clients(name,kind,url) VALUES('Fixture','qbittorrent','http://fixture.invalid') RETURNING id").fetch_one(&db).await.unwrap();
    let id:i64=sqlx::query_scalar("INSERT INTO grabbed_torrents(hash,series_id,torrent_name,state,imported_at,verification,release_mapping,
       imported_episode_coverage,imported_source_paths,download_client_id) VALUES(?,?,'Fixture','imported',CURRENT_TIMESTAMP,'verified',?,?,'[\"/retained/ova.mkv\"]',?) RETURNING id").bind(hash).bind(ova).bind(&old_mapping).bind(&coverage).bind(client_id).fetch_one(&db).await.unwrap();
    // A settings edit makes an old grab timestamp insufficient. A later
    // native queue observation can still establish the client identity.
    sqlx::query("UPDATE grabbed_torrents SET grabbed_at=datetime('now','-2 days') WHERE id=?")
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        retired_pack::candidates(&db, 202, retired_pack::Purpose::RelatedUpgrade)
            .await
            .unwrap()
            .is_empty()
    );
    sqlx::query("INSERT INTO torrent_seed_reviews(client_id,hash,name,verdict,reason,control) VALUES(?,?,'Fixture','Unverified','Partial selection','Already paused; never resumed')").bind(client_id).bind(hash).execute(&db).await.unwrap();
    let prior = retired_pack::candidates(&db, 202, retired_pack::Purpose::RelatedUpgrade)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let wanted = HashSet::from([2, 5]);
    let present = StrictClient {
        preexisting_on_add: true,
        ..StrictClient::fixture()
    };
    assert!(
        !retired_pack::reconcile(&db, &prior, 202, &wanted, &present)
            .await
            .unwrap()
    );
    let native = Arc::new(StrictClient::fixture());
    *native.files.lock().unwrap() = names
        .iter()
        .map(|name| DownloadFile {
            name: name.clone(),
            size: 100,
            progress: 0.,
            wanted: true,
        })
        .collect();
    let client = SourceGuard {
        db: db.clone(),
        inner: native.clone(),
    };
    assert!(
        !retired_pack::reconcile(&db, &prior, 202, &HashSet::from([99]), &client)
            .await
            .unwrap()
    );
    sqlx::query("INSERT INTO pending_grabs(preview_id,info_hash,created_at,heartbeat_at) VALUES('picker',?,0,0)").bind(hash).execute(&db).await.unwrap();
    assert!(
        !retired_pack::reconcile(&db, &prior, 202, &wanted, &client)
            .await
            .unwrap()
    );
    sqlx::query("DELETE FROM pending_grabs WHERE preview_id='picker'")
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE torrent_seed_reviews SET blocked_at=CURRENT_TIMESTAMP WHERE hash=?")
        .bind(hash)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        !retired_pack::reconcile(&db, &prior, 202, &wanted, &client)
            .await
            .unwrap()
    );
    sqlx::query("UPDATE torrent_seed_reviews SET unblocked_at=CURRENT_TIMESTAMP WHERE hash=?")
        .bind(hash)
        .execute(&db)
        .await
        .unwrap();
    assert!(
        retired_pack::reconcile(&db, &prior, 202, &wanted, &client)
            .await
            .unwrap()
    );
    assert!(
        retired_pack::candidates(&db, 202, retired_pack::Purpose::RelatedUpgrade)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(client.resume(hash).await.is_err());
    let selected = vec![names[1].clone(), names[4].clone()];
    let mapping = ReleaseMapping::from_bound_source(&new.narrow_to(&selected).unwrap())
        .unwrap()
        .into_grouped_upgrade()
        .unwrap();
    let magnet = format!("magnet:?xt=urn:btih:{hash}");
    let prepared = add_bound(&client, &magnet, hash, &mapping).await.unwrap();
    assert_eq!(prepared.kept, Some(vec![1, 4]));
    assert_eq!(native.events().first(), Some(&"isolated add"));
    assert!(!native.events().contains(&"resume"));
    let job = source_replay::record(
        &db,
        hash,
        "TV selection",
        tv,
        &[2, 5],
        true,
        Some(&mapping),
        None,
        source_replay::SourceRef {
            client_id: Some(client_id),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .unwrap();
    assert_ne!(job.id, id);
    prepared.resume_after_record(&client).await.unwrap();
    assert_eq!(native.events().last(), Some(&"resume"));
    let receipt:(String,String,String,String,String,String)=sqlx::query_as("SELECT state,hash,retired_pack_hash,release_mapping,imported_episode_coverage,imported_source_paths FROM grabbed_torrents WHERE id=?").bind(id).fetch_one(&db).await.unwrap();
    assert_eq!(
        receipt,
        (
            "imported".into(),
            String::new(),
            hash.into(),
            old_mapping,
            coverage,
            r#"["/retained/ova.mkv"]"#.into()
        )
    );
    assert_eq!(
        source_numbering::lookup_exact(&db, hash, 1023)
            .await
            .unwrap()
            .unwrap()
            .proof,
        old
    );
}

#[tokio::test]
async fn missing_recovery_reuses_only_unowned_files_of_a_retired_season_pack() {
    use crate::models::{
        config,
        grabbed_torrents::{retired_pack, source_replay},
        monitoring, source_numbering,
    };
    use crate::services::{
        auto_search::finished_backfill_selection,
        download_client::source_guard::SourceGuard,
        recent_episodes::{Demand, Target},
        source_numbering::automatic::{DomainCandidate, resolve_unique},
    };
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
    use std::sync::Arc;

    let db = in_memory_pool().await;
    let reviewed = lagoon_proof();
    let owner = reviewed.target_anilist_id;
    let hash = &reviewed.info_hash;
    let names = &reviewed.published_files;
    let domain = &reviewed.domain;
    let full = resolve_unique(
        hash,
        names,
        &[domain.root_anilist_id],
        &[DomainCandidate {
            root_anilist_id: domain.root_anilist_id,
            domain: Ok(domain.clone()),
        }],
    )
    .unwrap()
    .build_proof_for_owner(owner, "https://nyaa.si/view/1428087")
    .unwrap()
    .unwrap();
    source_numbering::save_automatic(&db, &full).await.unwrap();
    let sid = seed_series(&db, owner, "Second Barrage").await;
    sqlx::query("UPDATE series SET format='TV',status='FINISHED',episodes=12,folder_name='Second Barrage',monitor_mode='all' WHERE id=?")
        .bind(sid).execute(&db).await.unwrap();
    let library = tempfile::tempdir().unwrap();
    let series_dir = library.path().join("Second Barrage");
    std::fs::create_dir_all(&series_dir).unwrap();
    std::fs::write(
        series_dir.join("Second Barrage - E06.mkv"),
        b"imported episode",
    )
    .unwrap();
    config::save_config(
        &db,
        &config::Config {
            media_root: library.path().to_str().unwrap().into(),
            rss_master_enabled: true,
            recent_episode_search_enabled: true,
            post_processing_enabled: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for ep in 1..=12 {
        monitoring::set_episode_monitored(&db, sid, ep, true)
            .await
            .unwrap();
    }
    let client_id:i64=sqlx::query_scalar("INSERT INTO download_clients(name,kind,url) VALUES('Test','qbittorrent','http://fixture.invalid') RETURNING id").fetch_one(&db).await.unwrap();
    assert_eq!(client_id, 1);
    let old_proof = full.narrow_to(&[names[17].clone()]).unwrap();
    let old = ReleaseMapping::from_bound_source(&old_proof).unwrap();
    let old_json = serde_json::to_string(&old).unwrap();
    let coverage = serde_json::json!({sid.to_string():[6]}).to_string();
    let id:i64=sqlx::query_scalar("INSERT INTO grabbed_torrents(hash,series_id,torrent_name,state,imported_at,verification,release_mapping,episode_numbers,imported_episode_coverage,imported_source_paths,download_client_id) VALUES(?,?,'Test pack','imported',CURRENT_TIMESTAMP,'verified',?,'[6]',?,?,?) RETURNING id")
        .bind(hash).bind(sid).bind(&old_json).bind(&coverage).bind(r#"["/source/episode6.mkv"]"#).bind(client_id).fetch_one(&db).await.unwrap();
    let wanted: Vec<_> = (1..=12).filter(|ep| *ep != 6).collect();
    let selection = finished_backfill_selection(&full, owner, 12, &wanted).unwrap();
    let mapping = ReleaseMapping::from_bound_source(&selection)
        .unwrap()
        .into_missing_backfill()
        .unwrap();
    let target = Target {
        series_id: sid,
        provider_id: owner,
        episode: 1,
        airing_at: 0,
        folder_name: "Second Barrage".into(),
        title: "Second Barrage".into(),
    };
    let present = Arc::new(StrictClient {
        preexisting_on_add: true,
        ..StrictClient::fixture()
    });
    let state = build_test_app_state(db.clone(), Some(present.clone()));
    Demand::capture(&state, target.clone()).await.unwrap();
    assert!(!retired_pack::needs_isolated_add(&db, hash).await.unwrap());
    assert!(present.events().is_empty());
    let native = Arc::new(StrictClient::fixture());
    let client = Arc::new(SourceGuard {
        db: db.clone(),
        inner: native.clone(),
    });
    let state = build_test_app_state(db.clone(), Some(client.clone()));
    Demand::capture(&state, target).await.unwrap();
    assert!(retired_pack::needs_isolated_add(&db, hash).await.unwrap());
    assert!(native.events().is_empty());

    let record = |mapping: ReleaseMapping| {
        let db = db.clone();
        async move {
            source_replay::record(
                &db,
                hash,
                "Test pack",
                sid,
                &mapping.episodes(),
                true,
                Some(&mapping),
                None,
                source_replay::SourceRef {
                    client_id: Some(client_id),
                    ..Default::default()
                },
            )
            .await
        }
    };
    assert!(
        record(old)
            .await
            .is_err_and(|error| error.to_string().contains("previous import"))
    );
    let prepared = add_new_bound(
        client.as_ref(),
        &format!("magnet:?xt=urn:btih:{hash}"),
        hash,
        &mapping,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        prepared.kept,
        Some((12..24).filter(|idx| *idx != 17).collect())
    );
    assert_eq!(native.events().first(), Some(&"isolated add"));
    assert!(!native.events().contains(&"resume"));
    let next = record(mapping).await.unwrap().unwrap();
    assert_ne!(id, next.id);
    prepared.resume_after_record(client.as_ref()).await.unwrap();
    assert_eq!(native.events().last(), Some(&"resume"));
    let receipt:(String,String,String,String,String,String)=sqlx::query_as("SELECT state,hash,retired_pack_hash,release_mapping,imported_episode_coverage,imported_source_paths FROM grabbed_torrents WHERE id=?").bind(id).fetch_one(&db).await.unwrap();
    assert_eq!(
        receipt,
        (
            "imported".into(),
            String::new(),
            hash.clone(),
            old_json,
            coverage,
            r#"["/source/episode6.mkv"]"#.into()
        )
    );
    assert_eq!(
        std::fs::read(series_dir.join("Second Barrage - E06.mkv")).unwrap(),
        b"imported episode"
    );
}
