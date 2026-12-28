//! A read-only readiness check, never a remote commit. The original source
//! path stays registered in Jellyfin. Ryokan alone publishes the new bytes.
use super::JellyfinClient;
use crate::models::config::Config;
use crate::services::{http_body::read_capped, media, media_info::FileIdentity};
use reqwest::{StatusCode, header::AUTHORIZATION};
use serde::Deserialize;
use sqlx::SqlitePool;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub(crate) const HOLD: &str = "Import protection: waiting for Jellyfin Companion";
const CHANGED: &str =
    "Import protection: the Jellyfin replacement changed. Existing media was kept.";
const COMPANION_ID: &str = "948884d334654b159b4a3731b4d95cec";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    nonce: String,
    status: Status,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Ready,
    Unmanaged,
}

type Registration = (i32, String, String);

async fn registration(db: &SqlitePool, series: i64) -> Result<Option<Registration>, String> {
    sqlx::query_as(
        "SELECT s.anilist_id,s.folder_name,a.folder_name FROM series s
        JOIN series_library_aliases a ON a.series_id=s.id WHERE s.id=?",
    )
    .bind(series)
    .fetch_optional(db)
    .await
    .map_err(|_| CHANGED.into())
}

pub(crate) async fn identity(path: &Path) -> Result<FileIdentity, String> {
    let meta = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| CHANGED)?;
    if !meta.is_file()
        || meta.len() == 0
        || tokio::fs::canonicalize(path).await.map_err(|_| CHANGED)? != path
    {
        return Err(CHANGED.into());
    }
    FileIdentity::from_metadata(&meta).map_err(|_| CHANGED.into())
}

pub(crate) struct Replacement {
    series: i64,
    episode: i32,
    owner: Registration,
    pub previous: PathBuf,
    original: FileIdentity,
    pub staged: PathBuf,
    pub published: bool,
}

impl Replacement {
    pub(crate) async fn plan(
        db: &SqlitePool,
        cfg: &Config,
        series: i64,
        episode: i32,
        old: &[(PathBuf, media::EpisodeSpan)],
        dest: &Path,
    ) -> Result<Option<Self>, String> {
        let [(path, span)] = old else { return Ok(None) };
        if cfg.jellyfin_url.trim().is_empty()
            || cfg.jellyfin_api_key.trim().is_empty()
            || episode < 1
            || span.first != episode
            || span.last != episode
            || path.parent() != dest.parent()
            || !media::is_library_file(dest)
            || path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("strm"))
        {
            return Ok(None);
        }
        let Some(ext) = dest.extension().and_then(|e| e.to_str()) else {
            return Ok(None);
        };
        // Only the shared Jellyfin view assigns aliases. Keep imports without
        // a view independent of Jellyfin availability.
        let Some(owner) = registration(db, series).await? else {
            return Ok(None);
        };
        if owner.0 == 0
            || !media::usable_library_path(&owner.1)
            || !media::usable_folder_name(&owner.2)
        {
            return Err(CHANGED.into());
        }
        let root = Path::new(&cfg.media_root).join(&owner.1);
        if path.parent() != Some(root.join("Season 01").as_path()) {
            return Ok(None);
        }
        let original = identity(path).await?;
        // Never reuse a possibly hardlinked landing file left by an interrupted copy.
        let staged = path.with_file_name(format!(
            ".ryokan-{}.{ext}.ryokan-new",
            hex::encode(rand::random::<[u8; 16]>())
        ));
        Ok(Some(Self {
            series,
            episode,
            owner,
            previous: path.clone(),
            original,
            staged,
            published: false,
        }))
    }

    pub(crate) async fn recheck(
        &self,
        db: &SqlitePool,
        expected: &FileIdentity,
    ) -> Result<(), String> {
        if registration(db, self.series).await?.as_ref() != Some(&self.owner)
            || identity(&self.previous).await? != self.original
            || identity(&self.staged).await? != *expected
        {
            return Err(CHANGED.into());
        }
        Ok(())
    }

    pub(crate) async fn ready(&self, cfg: &Config, staged: &FileIdentity) -> Result<bool, String> {
        let client = JellyfinClient::new(&cfg.jellyfin_url, &cfg.jellyfin_api_key);
        let root = Path::new(&cfg.media_root).join(&self.owner.1);
        let nonce = hex::encode(rand::random::<[u8; 16]>());
        let request = serde_json::json!({
            "alias":self.owner.2, "sourceProviderId":self.owner.0, "episode":self.episode,
            "previous":self.previous.strip_prefix(&root).map_err(|_| CHANGED)?.to_str().ok_or(CHANGED)?,
            "staged":self.staged.strip_prefix(&root).map_err(|_| CHANGED)?.to_str().ok_or(CHANGED)?,
            "previousBytes":self.original.size, "stagedBytes":staged.size, "nonce":nonce,
        });
        let response = client
            .http
            .post(format!("{}/RyokanCompanion/Replacement", client.base_url))
            .header(AUTHORIZATION, client.auth_header())
            .timeout(Duration::from_secs(5))
            .json(&request)
            .send()
            .await
            .map_err(|_| HOLD)?;
        match response.status() {
            StatusCode::OK => {
                let body = read_capped(response, 1024).await.map_err(|_| HOLD)?;
                let answer: Reply = serde_json::from_slice(&body).map_err(|_| HOLD)?;
                if answer.nonce != nonce {
                    return Err(HOLD.into());
                }
                Ok(matches!(answer.status, Status::Ready))
            }
            // A missing route alone could be a proxy error. Only fall back
            // when Jellyfin confirms an older installation or no plugin.
            StatusCode::NOT_FOUND if legacy(&client).await => Ok(false),
            StatusCode::CONFLICT => Err(format!(
                "{HOLD} to verify the episode and finish playback or maintenance."
            )),
            code => Err(format!("{HOLD} (HTTP {}).", code.as_u16())),
        }
    }
}

async fn legacy(client: &JellyfinClient) -> bool {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Plugin {
        id: String,
        version: String,
    }
    let Ok(response) = client
        .http
        .get(format!("{}/Plugins", client.base_url))
        .header(AUTHORIZATION, client.auth_header())
        .timeout(Duration::from_secs(5))
        .send()
        .await
    else {
        return false;
    };
    if response.status() != StatusCode::OK {
        return false;
    }
    let Ok(body) = read_capped(response, 1024 * 1024).await else {
        return false;
    };
    let Ok(plugins) = serde_json::from_slice::<Vec<Plugin>>(&body) else {
        return false;
    };
    plugins.iter().all(|p| {
        !p.id.replace('-', "").eq_ignore_ascii_case(COMPANION_ID)
            || p.version
                .strip_prefix("0.")
                .and_then(|v| v.split('.').next()?.parse::<u32>().ok())
                .is_some_and(|minor| minor < 18)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{in_memory_pool, seed_series};
    use serde_json::{Value, json};
    use std::fs;
    use wiremock::{
        Mock, MockServer, Request, ResponseTemplate,
        matchers::{header, method, path},
    };

    const ROUTE: &str = "/jf/RyokanCompanion/Replacement";

    async fn fixture(
        server: &MockServer,
    ) -> (
        tempfile::TempDir,
        SqlitePool,
        Config,
        Replacement,
        FileIdentity,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let cfg = Config {
            media_root: root.to_str().unwrap().into(),
            jellyfin_url: format!("{}/jf/", server.uri()),
            jellyfin_api_key: "fixture".into(),
            ..Default::default()
        };
        let db = in_memory_pool().await;
        let series = seed_series(&db, 101, "Show").await;
        sqlx::query("INSERT INTO series_library_aliases(series_id,folder_name) VALUES(?, 'Alias')")
            .bind(series)
            .execute(&db)
            .await
            .unwrap();
        let path = root.join("Show/Season 01/E02.mkv");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"old").unwrap();
        let old = [(path.clone(), media::EpisodeSpan::single(Some(1), 2))];
        let plan = Replacement::plan(&db, &cfg, series, 2, &old, &path)
            .await
            .unwrap()
            .unwrap();
        fs::write(&plan.staged, b"new").unwrap();
        let staged = identity(&plan.staged).await.unwrap();
        (dir, db, cfg, plan, staged)
    }

    #[tokio::test]
    async fn missing_route_requires_confirmed_legacy_or_absent_companion() {
        let server = MockServer::start().await;
        let (_dir, _db, cfg, plan, staged) = fixture(&server).await;
        Mock::given(method("POST"))
            .and(path(ROUTE))
            .respond_with(ResponseTemplate::new(404))
            .expect(4)
            .mount(&server)
            .await;
        let id = "948884D3-3465-4B15-9B4A-3731B4D95CEC";
        for (plugins, legacy) in [
            (json!([]), true),
            (json!([{"Id":id,"Version":"0.17.0.0"}]), true),
            (json!([{"Id":id,"Version":"0.18.0.0"}]), false),
            (json!([{"Id":id,"Version":"unknown"}]), false),
        ] {
            let _list = Mock::given(method("GET"))
                .and(path("/jf/Plugins"))
                .and(header("Authorization", r#"MediaBrowser Token="fixture""#))
                .respond_with(ResponseTemplate::new(200).set_body_json(plugins))
                .expect(1)
                .mount_as_scoped(&server)
                .await;
            let reply = plan.ready(&cfg, &staged).await;
            if legacy {
                assert_eq!(reply, Ok(false));
            } else {
                assert!(reply.unwrap_err().starts_with(HOLD));
            }
        }
    }

    #[tokio::test]
    async fn refusal_and_redirect_hold_but_matching_unmanaged_is_allowed() {
        let server = MockServer::start().await;
        let (_dir, _db, cfg, plan, staged) = fixture(&server).await;
        for code in [403, 409, 307] {
            let _reply = Mock::given(method("POST"))
                .and(path(ROUTE))
                .respond_with(ResponseTemplate::new(code).insert_header("Location", "/elsewhere"))
                .expect(1)
                .mount_as_scoped(&server)
                .await;
            assert!(
                plan.ready(&cfg, &staged)
                    .await
                    .unwrap_err()
                    .starts_with(HOLD)
            );
        }
        Mock::given(method("POST"))
            .and(path(ROUTE))
            .respond_with(|req: &Request| {
                let body = req.body_json::<Value>().unwrap();
                ResponseTemplate::new(200)
                    .set_body_json(json!({"nonce":body["nonce"],"status":"unmanaged"}))
            })
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(plan.ready(&cfg, &staged).await, Ok(false));
        assert_eq!(server.received_requests().await.unwrap().len(), 4);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn recheck_rejects_replaced_inodes_and_reassigned_alias() {
        let (_dir, db, _cfg, plan, staged) = fixture(&MockServer::start().await).await;
        for path in [&plan.previous, &plan.staged] {
            let saved = path.with_extension("saved");
            let modified = path.metadata().unwrap().modified().unwrap();
            fs::rename(path, &saved).unwrap();
            fs::write(path, b"alt").unwrap();
            fs::File::open(path)
                .unwrap()
                .set_modified(modified)
                .unwrap();
            assert_eq!(plan.recheck(&db, &staged).await, Err(CHANGED.to_owned()));
            fs::rename(saved, path).unwrap();
            plan.recheck(&db, &staged).await.unwrap();
        }
        sqlx::query("UPDATE series_library_aliases SET folder_name='Changed' WHERE series_id=?")
            .bind(plan.series)
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(plan.recheck(&db, &staged).await, Err(CHANGED.to_owned()));
    }
}
