//! Release a qBittorrent slot only after an exact Ryokan attempt stops.
use std::sync::Arc;

use crate::AppState;
use crate::handlers::settings::CONFIG_WRITE_LOCK;
use crate::models::{
    config,
    grabbed_torrents::{GrabbedTorrent, stalled},
};
use crate::services::download_client::{
    DownloadClient, DownloadItem, DownloadStallState, normalize_info_hash,
    source_guard::SOURCE_ACTION_LOCK,
};

const INACTIVE_SECONDS: i64 = 60 * 60;
// Standalone grabs are recorded just after add. A later native add of the
// same hash is not the recorded attempt.
const ADD_TIME_TOLERANCE_SECONDS: u64 = 120;

pub(super) async fn pause_if_idle(
    state: &AppState,
    grab: &GrabbedTorrent,
    client_id: i64,
    client: &Arc<dyn DownloadClient>,
    item: &DownloadItem,
) -> Result<(), String> {
    let [episode] = grab.episode_numbers.as_slice() else {
        return Ok(());
    };
    if grab.is_batch
        || grab.download_client_id != Some(client_id)
        || client.sonarr_impl_name() != "QBittorrent"
        || !matches!(
            item.state.as_str(),
            "metaDL" | "stalledDL" | "pausedDL" | "stoppedDL"
        )
        || !super::grab_is_stale(&grab.grabbed_at, INACTIVE_SECONDS)
    {
        return Ok(());
    }
    let Some(hash) =
        normalize_info_hash(&grab.hash).filter(|hash| item.hash.eq_ignore_ascii_case(hash))
    else {
        return Ok(());
    };

    // run_once holds the import lock. Use the same order as source retirement.
    let _config_guard = CONFIG_WRITE_LOCK.lock().await;
    let _actions = SOURCE_ACTION_LOCK.write().await;
    if state
        .client_by_id(client_id)
        .await
        .is_none_or(|current| !Arc::ptr_eq(&current, client))
    {
        return Ok(());
    }
    let Some((reason, grabbed_at)) = stalled::current(&state.db, grab, *episode)
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(());
    };
    if (!reason.is_empty() && !reason.starts_with(stalled::PAUSE_INTENT))
        || (reason.is_empty() && matches!(item.state.as_str(), "pausedDL" | "stoppedDL"))
    {
        return Ok(());
    }
    let Some(native) = client.download_stall(&hash, INACTIVE_SECONDS).await? else {
        return Ok(());
    };
    let intent = format!("{}{}", stalled::PAUSE_INTENT, native.added_at);
    if native.added_at.abs_diff(grabbed_at) > ADD_TIME_TOLERANCE_SECONDS
        || (!reason.is_empty() && reason != intent)
        || native.state == DownloadStallState::Other
    {
        if reason.starts_with(stalled::PAUSE_INTENT) {
            stalled::set_intent(&state.db, grab, &reason, "")
                .await
                .map_err(|error| error.to_string())?;
        }
        return Ok(());
    }
    if native.state == DownloadStallState::Idle {
        let cfg = config::get_config(&state.db)
            .await
            .map_err(|error| error.to_string())?;
        if !cfg.as_ref().is_some_and(|cfg| {
            cfg.auto_redownload_failed && crate::services::recent_episodes::enabled(cfg)
        }) || !stalled::set_intent(&state.db, grab, &reason, &intent)
            .await
            .map_err(|error| error.to_string())?
        {
            return Ok(());
        }
        client.pause(&hash).await?;
        let confirmed = client.download_stall(&hash, INACTIVE_SECONDS).await?;
        if !confirmed.is_some_and(|current| {
            current.added_at == native.added_at && current.state == DownloadStallState::Paused
        }) {
            return Ok(());
        }
    } else if reason != intent {
        return Ok(());
    }
    stalled::finish(&state.db, grab, *episode, &intent)
        .await
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{download_clients, grabbed_torrents, monitoring};
    use crate::services::download_client::rebuild_clients_cache;
    use crate::test_support::{build_test_app_state, in_memory_pool, seed_series};
    use std::sync::atomic::{AtomicBool, Ordering};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn guarded_download_stall_waits_for_readback_and_keeps_source_files() {
        let db = in_memory_pool().await;
        let sid = seed_series(&db, 501, "Example").await;
        monitoring::set_episode_monitored(&db, sid, 4, true)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO config(id,rss_master_enabled,recent_episode_search_enabled,
                post_processing_enabled,auto_redownload_failed) VALUES(1,1,1,1,1)
             ON CONFLICT(id) DO UPDATE SET rss_master_enabled=1,recent_episode_search_enabled=1,
                post_processing_enabled=1,auto_redownload_failed=1",
        )
        .execute(&db)
        .await
        .unwrap();
        let server = MockServer::start().await;
        let client_id = download_clients::insert(
            &db,
            download_clients::DownloadClientForm {
                name: "Fixture qBittorrent",
                kind: "qbittorrent",
                url: &server.uri(),
                username: "test",
                password: "test",
                label: "anime",
                download_path: "",
                enabled: true,
                is_default: true,
            },
        )
        .await
        .unwrap();
        let state = build_test_app_state(db.clone(), None);
        rebuild_clients_cache(&state.download_clients, &db).await;
        let client = state.client_by_id(client_id).await.unwrap();
        let hash = "a".repeat(40);
        let added_at = chrono::Utc::now().timestamp() - 7200;
        let grab_id: i64 = sqlx::query_scalar(
            "INSERT INTO grabbed_torrents(hash,torrent_name,series_id,episode_numbers,
                download_client_id,state,grabbed_at) VALUES(?,'Example - 04',?,'[4]',?,'pending',datetime(?,'unixepoch'))
             RETURNING id",
        ).bind(&hash).bind(sid).bind(client_id).bind(added_at).fetch_one(&db).await.unwrap();
        sqlx::query(
            "INSERT INTO episode_grab_history(series_id,episode_number,quality_tag,release_title,release_group,file_name,size_bytes,is_batch,state)
             VALUES(?,4,'WEB-1080p','Example - 04','','',1,0,'grabbed')",
        ).bind(sid).execute(&db).await.unwrap();
        Mock::given(method("POST"))
            .and(path("/api/v2/auth/login"))
            .respond_with(ResponseTemplate::new(200).set_body_string("Ok."))
            .mount(&server)
            .await;
        let available = Arc::new(AtomicBool::new(false));
        let page_state = available.clone();
        let response_hash = hash.clone();
        let response = move |_: &wiremock::Request| {
            let status = if page_state.load(Ordering::SeqCst) {
                "stoppedDL"
            } else {
                "metaDL"
            };
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                "hash": response_hash, "name": "Example - 04", "category": "anime",
                "state": status, "progress": 0.0, "size": 0, "dlspeed": 0, "eta": 0,
                "added_on": added_at, "last_activity": added_at, "time_active": 7200,
                "num_seeds": 0, "num_complete": 0
            }]))
        };
        Mock::given(method("GET"))
            .and(path("/api/v2/torrents/info"))
            .respond_with(response)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v2/transfer/info"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"connection_status":"connected"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v2/torrents/stop"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v2/torrents/delete"))
            .respond_with(ResponseTemplate::new(400))
            .expect(0)
            .mount(&server)
            .await;

        let grab = grabbed_torrents::get_by_id(&db, grab_id)
            .await
            .unwrap()
            .unwrap();
        available.store(true, Ordering::SeqCst);
        let item = client.list_scoped_fresh().await.unwrap().remove(0);
        pause_if_idle(&state, &grab, client_id, &client, &item)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT failure_reason FROM grabbed_torrents WHERE id=?"
            )
            .bind(grab_id)
            .fetch_one(&db)
            .await
            .unwrap(),
            "",
            "a manual pause has no automatic intent"
        );
        available.store(false, Ordering::SeqCst);
        let item = client.list_scoped_fresh().await.unwrap().remove(0);
        pause_if_idle(&state, &grab, client_id, &client, &item)
            .await
            .unwrap();
        assert!(
            grabbed_torrents::get_all_pending(&db)
                .await
                .unwrap()
                .iter()
                .any(|row| row.id == grab_id)
        );
        available.store(true, Ordering::SeqCst);
        let item = client.list_scoped_fresh().await.unwrap().remove(0);
        pause_if_idle(&state, &grab, client_id, &client, &item)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_as::<_, (String, String)>(
                "SELECT state,failure_reason FROM grabbed_torrents WHERE id=?"
            )
            .bind(grab_id)
            .fetch_one(&db)
            .await
            .unwrap(),
            ("failed".into(), stalled::REASON.into()),
        );
        assert_eq!(
            sqlx::query_scalar::<_, String>(
                "SELECT state FROM episode_grab_history WHERE series_id=? AND episode_number=4"
            )
            .bind(sid)
            .fetch_one(&db)
            .await
            .unwrap(),
            "failed",
        );
        assert!(grabbed_torrents::is_blocklisted_release(&db, sid, &hash, "different name").await);
        assert!(
            !grabbed_torrents::is_blocklisted_release(&db, sid, &"b".repeat(40), "Example - 04")
                .await
        );
        assert_eq!(
            grabbed_torrents::count_recent_failed(&db, sid, 12)
                .await
                .unwrap(),
            0
        );
        assert!(
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|request| {
                    request.url.path() == "/api/v2/torrents/info"
                        && request
                            .url
                            .query_pairs()
                            .any(|(key, value)| key == "hashes" && value == hash)
                })
        );
    }
}
