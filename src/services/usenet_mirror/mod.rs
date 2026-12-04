//! Reuse a saved torrent pack map with a same-content NZB. Only a new
//! NZBGet job owns this selection. The torrent job is never contacted.

mod content;
mod nzb;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::models::{grabbed_torrents, indexers, source_numbering as saved};
use crate::services::{
    anilist::AnimeDetail,
    auto_search, download_client, http_body, language_preferences, media_info, media_requirements,
    nyaa, post_processing,
    release_numbering::ReleaseMapping,
    source_numbering::{BoundSourceProof, loader},
};

use content::FileProof;

const SOURCE_LIMIT: usize = 3;
const NZB_PROBE_LIMIT: usize = 6;

static MIRROR_HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("Usenet mirror HTTP client")
});

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Mirror {
    files: Vec<FileProof>,
}

impl Mirror {
    pub(crate) fn validate(&self, proof: &BoundSourceProof) -> Result<(), String> {
        let names: HashSet<_> = self.files.iter().map(|f| basename(&f.name)).collect();
        if self.files.len() != proof.selected_files.len()
            || names.len() != self.files.len()
            || self.files.iter().any(|file| {
                !file.valid()
                    || !plain_filename(basename(&file.name))
                    || !proof.selected_files.iter().any(|f| f.name == file.name)
            })
        {
            return Err("Usenet mirror selection differs from the saved episode map".into());
        }
        Ok(())
    }

    pub(crate) fn source_path(&self, filename: &str) -> Result<&str, String> {
        self.files
            .iter()
            .find(|file| basename(&file.name) == filename)
            .map(|file| file.name.as_str())
            .ok_or_else(|| "Unexpected video in the verified Usenet selection".into())
    }

    /// Verify every selected video before any library placement. The normal
    /// import repeats its requirements check when it stages each file.
    pub(crate) async fn preflight(
        &self,
        state: &crate::AppState,
        cfg: &crate::models::config::Config,
        series_id: i64,
        source_base: &Path,
        files: &[download_client::DownloadFile],
    ) -> Result<HashMap<usize, media_info::FileIdentity>, String> {
        let effective = language_preferences::effective_config(&state.db, cfg, series_id).await?;
        let policy = media_requirements::Policy::from_config(&effective);
        if !policy.enabled {
            return Err("Usenet pack verification needs active media requirements".into());
        }

        let videos: Vec<_> = files
            .iter()
            .enumerate()
            .filter(|(_, f)| post_processing::is_video_file(&f.name))
            .collect();
        let names: HashSet<_> = videos.iter().map(|(_, f)| f.name.as_str()).collect();
        if videos.len() != self.files.len() || names.len() != videos.len() {
            return Err("Usenet output does not contain the exact selected videos".into());
        }
        let mut checks = Vec::with_capacity(videos.len());
        for (index, file) in videos {
            let proof = self
                .files
                .iter()
                .find(|f| basename(&f.name) == file.name)
                .ok_or("Unexpected video in the verified Usenet selection")?;
            if !file.wanted || !plain_filename(&file.name) {
                return Err("Usenet output does not contain the exact selected videos".into());
            }
            let path = source_base.join(&file.name);
            if !post_processing::resolves_to_file_inside(&path, source_base) {
                return Err("Usenet mirror file is outside its job folder".into());
            }
            checks.push((index, proof.clone(), path));
        }
        let verified = tokio::task::spawn_blocking(move || {
            checks
                .into_iter()
                .map(|(index, proof, path)| {
                    let identity = proof.verify(&path)?;
                    Ok((index, path, identity))
                })
                .collect::<Result<Vec<_>, String>>()
        })
        .await
        .map_err(|_| "Usenet pack content verification did not finish")??;

        let mut identities = HashMap::with_capacity(verified.len());
        for (index, path, identity) in verified {
            if !post_processing::resolves_to_file_inside(&path, source_base) {
                return Err("Usenet mirror file is outside its job folder".into());
            }
            let info =
                media_info::inspect_with_sidecars(&state.db, &path, &[], None, self.files.len())
                    .await
                    .map_err(|e| format!("Usenet mirror media inspection failed: {e}"))?;
            if info.identity != identity {
                return Err("Usenet mirror file changed during verification".into());
            }
            policy.validate_minimum(&info)?;
            identities.insert(index, identity);
        }
        Ok(identities)
    }
}

pub(crate) fn client_id(key: &str) -> Option<i64> {
    let (id, _) = key.strip_prefix("nzbget-")?.split_once('-')?;
    let id = id.parse().ok()?;
    download_client::nzbget::owns_job_key(key, id).then_some(id)
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn plain_filename(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "." | "..")
        && !name.contains(['/', '\\', '\0'])
        && !name.chars().any(char::is_control)
}

pub(crate) struct Selection {
    pub(crate) result: nyaa::SearchResult,
    pub(crate) nzb: Vec<u8>,
    pub(crate) selection_key: String,
}

/// Eligible mirrors have already passed the ordinary search scoring and
/// blocklist. Their filenames alone cannot establish a release identity.
pub(crate) async fn select(
    state: &crate::AppState,
    detail: &AnimeDetail,
    series_id: i64,
    wanted: &[i32],
    mut candidates: Vec<nyaa::SearchResult>,
    nyaa_enabled: bool,
) -> Result<Option<Selection>, String> {
    if candidates.is_empty() || !nyaa_enabled {
        return Ok(None);
    }
    let query = sqlx::query_scalar::<_, String>(
        "SELECT info_hash FROM source_numbering_decisions WHERE target_anilist_id=? ORDER BY id DESC LIMIT ?",
    );
    let hashes = query
        .bind(detail.id)
        .bind(SOURCE_LIMIT as i64)
        .fetch_all(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    if hashes.is_empty() {
        return Ok(None);
    }
    let mut packs = Vec::new();
    let mut views = None;
    for hash in hashes {
        if grabbed_torrents::is_blocklisted_release(&state.db, series_id, &hash, "").await {
            continue;
        }
        let Some(decision) = saved::lookup_exact(&state.db, &hash, detail.id).await? else {
            continue;
        };
        let proof = decision.proof;
        let Ok(narrowed) = auto_search::finished_backfill_selection(
            &proof,
            detail.id,
            detail.episodes.unwrap_or_default(),
            wanted,
        ) else {
            continue;
        };
        let publication = match proof.publication_url() {
            Some(url) => url.to_owned(),
            None => {
                // A human review may predate saving the publication link.
                // Resolve it by exact hash, independent of available seeds.
                if views.is_none() {
                    let options = nyaa::SearchOptions {
                        query: detail.title_romaji.clone(),
                        ..Default::default()
                    };
                    views = Some(nyaa::search(&options, 1).await?.results);
                }
                let Some(hit) = views.iter().flatten().find(|hit| hit.info_hash == hash) else {
                    continue;
                };
                hit.link.clone()
            }
        };
        if loader::refresh(&state.db, &proof).await.is_err() {
            continue;
        }
        if let Ok(metainfo) = nyaa::fetch_recovery_metainfo(&publication, &hash).await {
            packs.push((narrowed, metainfo));
        }
    }
    if packs.is_empty() {
        return Ok(None);
    }

    candidates.sort_by_key(|c| !c.is_batch);
    let mut fetched = 0;
    for mut result in candidates {
        let Some(indexer_id) = result.indexer_id else {
            continue;
        };
        let Some(indexer) = indexers::get_by_id(&state.db, indexer_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            continue;
        };
        if !indexer.enabled || indexer.kind != "newznab" || result.replay_episodes.is_some() {
            continue;
        }
        if state
            .client_for_indexer_with_id(Some(indexer_id))
            .await
            .is_none_or(|(client, _)| client.sonarr_impl_name() != "Nzbget")
        {
            continue;
        }
        if fetched == NZB_PROBE_LIMIT {
            break;
        }
        fetched += 1;
        let Ok(bytes) = fetch_nzb(&indexer.url, &result.torrent).await else {
            continue;
        };
        let (returned_packs, matched) = tokio::task::spawn_blocking(move || {
            let matched = packs.iter().find_map(|(proof, metainfo)| {
                let (nzb, receipts) = content::prepare(metainfo, proof, &bytes).ok()?;
                Some((proof.clone(), nzb, receipts))
            });
            (packs, matched)
        })
        .await
        .map_err(|_| "Usenet pack manifest check did not finish")?;
        packs = returned_packs;
        let Some((proof, nzb, files)) = matched else {
            continue;
        };
        let selection_key = format!("verified-mirror:{}:{wanted:?}", proof.info_hash);
        result.release_mapping = Some(
            ReleaseMapping::from_bound_source(&proof)?
                .into_missing_backfill()?
                .with_usenet_mirror(Mirror { files })?,
        );
        result.is_batch = true;
        result.info_hash.clear();
        return Ok(Some(Selection {
            result,
            nzb,
            selection_key,
        }));
    }
    Err("No Usenet result matched the complete verified pack manifest".into())
}

async fn fetch_nzb(base: &str, url: &str) -> Result<Vec<u8>, String> {
    let base = reqwest::Url::parse(base).map_err(|_| "Invalid Usenet indexer endpoint")?;
    let url = reqwest::Url::parse(url).map_err(|_| "Invalid NZB URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.origin() != base.origin()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("NZB URL must use the configured indexer origin".into());
    }
    let reply = MIRROR_HTTP
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(|_| "Could not read NZB mirror from the indexer")?;
    http_body::read_capped(reply, nzb::NZB_LIMIT).await
}
