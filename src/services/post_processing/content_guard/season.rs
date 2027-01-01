//! Same-length episodes from a later season evade runtime anomaly checks.
//! Use the *last completed* source, not a pending replacement's quality tag.
use super::{FileIdentity, HashMap, Path, SqlitePool, special::Source};
use crate::services::release_numbering::{
    ReleaseMapping, SeasonTitles, directors_cut, regular_episode_format,
};
use crate::services::{paths, post_processing::tdarr_attestation};

const EDIT_REVIEW: &str = "The Director’s Cut may combine or renumber broadcast episodes. Compare the edition with this slot before replacing the file.";
const REVIEW: &str = "The source names another season, but the episode or installed file cannot be verified. Review the current file.";

#[derive(sqlx::FromRow)]
struct Record {
    series_id: i64,
    owner: i64,
    format: String,
    count: Option<i32>,
    episode: i32,
    release_title: String,
    original: Option<String>,
    mapping: Option<String>,
    allowed: bool,
    receipt: Option<String>,
    imported_ms: Option<i64>,
    episode_titles: String,
    #[sqlx(flatten)]
    listing: Source,
}

#[derive(Clone)]
pub(super) struct Proof {
    pub name: String,
    pub listing: Source,
    pub titles: SeasonTitles,
    path: String,
    identity: String,
    imported_ms: Option<i64>,
}

impl Proof {
    pub async fn current(&self, path: &Path, identity: &FileIdentity) -> bool {
        if Path::new(&self.path) != path {
            return false;
        }
        if self.identity == identity.cache_key() {
            return true;
        }
        let (Some(imported), Some(db)) = (self.imported_ms, paths::env_nonblank("RYOKAN_TDARR_DB"))
        else {
            return false;
        };
        // A transcode can bridge only the installed file's identity. It
        // cannot establish a season, episode, owner or edition.
        if let Err(reason) = tdarr_attestation::verify_season(
            Path::new(&db),
            path,
            &self.identity,
            identity,
            imported,
        )
        .await
        {
            tracing::debug!(%reason, "Could not verify the Tdarr replacement for season repair");
            return false;
        }
        true
    }
}

pub(super) struct Finding {
    series_id: i64,
    review_reason: &'static str,
    proof: Option<Proof>,
    history: i64,
}

impl Finding {
    pub async fn confirm(&self, path: &Path, identity: &FileIdentity) -> Option<Proof> {
        let proof = self.proof.as_ref()?;
        proof.current(path, identity).await.then(|| proof.clone())
    }

    pub async fn review(&self, db: &SqlitePool, episode: i32) {
        use crate::models::library_activity::{self, Event};
        let mut event = Event::new(
            format!(
                "season-review:{}:{}:{}",
                self.series_id, episode, self.history
            ),
            "Held",
            Some(self.series_id),
            "",
            &format!("E{episode:02} · {}", self.review_reason),
        );
        event.detail = serde_json::json!({"episodes":[episode]}).to_string();
        library_activity::append(db, event).await;
    }
}

impl Record {
    // A verified, narrowed pack is stored as a single. Its parent listing
    // need not name the target, but the approved file and slot must agree.
    fn covered_by_proof(&self) -> bool {
        let Some(mapping) = self
            .mapping
            .as_deref()
            .and_then(|v| serde_json::from_str::<ReleaseMapping>(v).ok())
        else {
            return false;
        };
        let Some(proof) = mapping.bound_source() else {
            return false;
        };
        matches!(proof.selected_files.as_slice(), [f] if
            proof.target_anilist_id==self.owner && f.target_first==self.episode && f.target_last==self.episode
            && self.original.as_deref().is_some_and(|p| Path::new(p).ends_with(&f.name)) && mapping.validate().is_ok())
    }

    fn proof(&self, titles: &SeasonTitles, heading: &str) -> Option<(String, String)> {
        let media = Path::new(self.original.as_ref()?).file_name()?.to_str()?;
        let mapping: ReleaseMapping = serde_json::from_str(self.mapping.as_ref()?).ok()?;
        let episode_titles: Vec<Option<String>> =
            serde_json::from_str(&self.episode_titles).ok()?;
        if !self.allowed
            || !titles.unique_peer(heading)
            || !mapping.plain_episode(self.owner, self.episode)
            || titles.conflict(media).as_deref() != Some(heading)
            || !episode_titles
                .iter()
                .flatten()
                .any(|s| !s.trim().is_empty())
            || episode_titles
                .iter()
                .flatten()
                .any(|s| titles.episode_title_collision(heading, s))
        {
            return None;
        }
        for name in [&self.release_title, media] {
            let span = crate::services::media::parse_episode_span(&name.to_lowercase())?;
            if span.first != self.episode || span.last != self.episode {
                return None;
            }
        }
        let receipt: serde_json::Value = serde_json::from_str(self.receipt.as_ref()?).ok()?;
        Some((
            receipt["installed_path"].as_str()?.into(),
            receipt["installed_identity"].as_str()?.into(),
        ))
    }
}

pub(super) async fn findings(
    db: &SqlitePool,
    folder: &str,
) -> Result<HashMap<i32, Finding>, String> {
    let rows: Vec<(i64, Record)> = load(db, folder).await?;
    let Some((_, first)) = rows.first() else {
        return Ok(HashMap::new());
    };
    let titles = SeasonTitles::load(db, first.owner).await?;
    let mut result = HashMap::<i32, Finding>::new();
    for (history, row) in rows {
        if !regular_episode_format(&row.format, row.count) {
            continue;
        }
        let heading = titles.conflict(&row.release_title);
        let media = row
            .original
            .as_deref()
            .and_then(|p| Path::new(p).file_name()?.to_str());
        let source = media.and_then(|name| titles.conflict(name));
        let edited = titles
            .conflicts_cut(directors_cut(&row.release_title) || media.is_some_and(directors_cut));
        if !edited && heading.is_none() && source.is_none() {
            continue;
        }
        if row.covered_by_proof() {
            continue;
        }
        let proof = heading.filter(|_| !edited).and_then(|name| {
            let (path, identity) = row.proof(&titles, &name)?;
            Some(Proof {
                name,
                listing: row.listing.clone(),
                titles: titles.clone(),
                path,
                identity,
                imported_ms: row.imported_ms,
            })
        });
        result
            .entry(row.episode)
            .and_modify(|f| f.proof = None)
            .or_insert(Finding {
                series_id: row.series_id,
                review_reason: if edited { EDIT_REVIEW } else { REVIEW },
                proof,
                history,
            });
    }
    Ok(result)
}

async fn load(db: &SqlitePool, folder: &str) -> Result<Vec<(i64, Record)>, String> {
    #[derive(sqlx::FromRow)]
    struct Row {
        history: i64,
        #[sqlx(flatten)]
        record: Record,
    }
    // Join the exact generation of the import event. Ambiguous owners,
    // a stale install, a human override or a different numbering basis
    // are never permission to replace a file.
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT h.id history,s.id series_id,s.anilist_id owner,s.format,s.episodes count,
                h.episode_number episode,h.release_title,g.release_mapping mapping,
                unixepoch(g.imported_at)*1000 imported_ms,
                CASE WHEN json_valid(g.imported_source_paths) THEN json_extract(g.imported_source_paths,'$[0]') END original,
                COALESCE(g.hash,'') hash,g.source_identity,g.source_url,g.indexer_id,i.url indexer_url,i.kind indexer_kind,
                json_array(e.title,e.title_romaji,e.title_english,e.title_native) episode_titles,
                COALESCE(s.allow_upgrades AND g.reviewed_at IS NULL AND (t.series_id IS NULL OR t.manual_override=0)
                  AND g.episode_numbers=json_array(h.episode_number)
                  AND g.imported_episode_coverage=json_object(CAST(s.id AS TEXT),json_array(h.episode_number))
                  AND CASE WHEN json_valid(g.imported_source_paths) THEN json_array_length(g.imported_source_paths)=1 ELSE 0 END,0) allowed,
                CASE WHEN json_valid(a.detail) THEN CASE WHEN json_extract(a.detail,'$.file')=h.file_name
                  AND json_extract(a.detail,'$.release')=h.release_title AND json_extract(a.detail,'$.episodes')=json_array(h.episode_number)
                  THEN a.detail END END receipt
           FROM series s JOIN episode_grab_history h ON h.series_id=s.id AND h.state='completed'
           LEFT JOIN episode_quality_tags t ON t.series_id=s.id AND t.episode_number=h.episode_number
           LEFT JOIN series_episode_metadata e ON e.series_id=s.id AND e.episode_number=h.episode_number
           LEFT JOIN grabbed_torrents g ON g.series_id=s.id AND g.torrent_name=h.release_title AND g.is_batch=0 AND g.state='imported'
           LEFT JOIN indexers i ON i.id=g.indexer_id
           LEFT JOIN library_activity a ON a.grab_id=g.id AND a.series_id=s.id AND a.provider_id=s.anilist_id
                AND a.action IN ('Imported','Upgraded') AND a.operation_key='import:'||g.id||':'||g.grabbed_at||':'||s.id||':'||h.file_name
          WHERE s.folder_name=? AND h.is_batch=0 AND h.id=(SELECT max(id) FROM episode_grab_history
            WHERE series_id=s.id AND episode_number=h.episode_number AND state='completed')"
    )
    .bind(folder)
    .fetch_all(db)
    .await
    .map_err(|e| format!("{} · Cannot check season ownership: {e}", super::HOLD))?;
    Ok(rows.into_iter().map(|r| (r.history, r.record)).collect())
}
