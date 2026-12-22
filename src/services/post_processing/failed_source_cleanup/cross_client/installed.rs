//! No other rejected download can be the keeper. Instead prove a later
//! independent library placement and compare both entire episodes.
use super::super::{
    Policy, check_cut_labels,
    intermediate::{Library, Receipt},
};
use super::{
    AppState, Digest, Path, Plan, Retired, Sha256, SqliteConnection, error, exclude_retired, json,
    media_info, retained_source_guard, shortlist, standalone,
};

async fn plan(
    state: &AppState,
    db: &mut SqliteConnection,
    r: Retired,
    episode: i32,
    root: &Path,
    inspect: bool,
) -> Result<(Plan, Policy), String> {
    let candidate = r.candidate(root);
    let source = Path::new(&r.source);
    let receipt = Receipt::lookup(db, r.id, Some(r.failure_id)).await?;
    if receipt.job_key != r.hash
        || receipt.episode != episode
        || receipt.grabbed_at != r.grabbed_at
        || receipt.provider_id != r.provider_id
        || receipt.series_id != r.series_id
    {
        return Err("The placement no longer matches this retirement".into());
    }
    check_cut_labels([
        &r.release,
        source
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("Missing video name")?,
        &receipt.keeper_release,
        &receipt.file,
    ])?;
    standalone(source).await?;
    retained_source_guard::verify_source_title(&state.db, &candidate, true).await?;
    let library = Library::read(state, &receipt).await?;
    let conflict: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM episode_edition_reviews WHERE decision IS NULL AND
            (source_path=?1 OR current_path=?1 OR source_identity=?2 OR current_identity=?2))
          OR EXISTS(SELECT 1 FROM download_residue WHERE status='interrupted' AND grab=?3)",
    )
    .bind(library.keeper.to_str())
    .bind(&library.identity)
    .bind(receipt.keeper_grab)
    .fetch_one(db)
    .await
    .map_err(error)?;
    if conflict {
        return Err("Another cleanup or review needs this replacement".into());
    }
    if inspect {
        if tokio::fs::canonicalize(source).await.ok().as_deref() != Some(source) {
            return Err("The retired source is missing or aliased".into());
        }
        let rejected = media_info::inspect_cached_source(&state.db, source, &[], 1).await?;
        if rejected.identity.cache_key() != r.identity
            || !library
                .policy
                .minimum_failure_is_content_rejection(&rejected)
        {
            return Err(
                "The retired file has no confirmed minimum failure under current settings".into(),
            );
        }
        library.inspect(state, episode).await?;
    }
    let evidence = json!({
        "installed":receipt,"policy":library.policy_stamp(),
        "hash":r.hash,"client_id":r.client_id,"retirement_id":r.retirement_id,
        "blocked_at":r.blocked_at,"retired_at":r.retired_at,"failure_id":r.failure_id,
        "retirement_sha256":hex::encode(Sha256::digest(r.snapshot.as_bytes()))
    });
    let plan = Plan {
        grab_id: r.id,
        grabbed_at: r.grabbed_at,
        series_id: r.series_id,
        provider_id: r.provider_id,
        release: r.release,
        episode,
        source: r.source.into(),
        source_identity: r.identity,
        keeper: library.keeper,
        keeper_identity: library.identity,
        keeper_grab: receipt.keeper_grab,
        evidence,
    };
    Ok((plan, library.policy))
}

// Only an empty shortlist can take this path. A failed duplicate proof,
// multiple possible keepers or a reserved job can never fall through.
pub(in super::super) async fn inspect(
    state: &AppState,
    id: i64,
    root: &Path,
) -> Result<Option<(Plan, Policy)>, String> {
    let mut db = state.db.acquire().await.map_err(error)?;
    let (r, episode, keepers) = shortlist(&mut db, id, root).await?;
    if !keepers.is_empty() {
        return Ok(None);
    }
    plan(state, &mut db, r, episode, root, true).await.map(Some)
}

pub(in super::super) async fn confirm(
    state: &AppState,
    db: &mut SqliteConnection,
    p: &Plan,
) -> Result<(), String> {
    let root = p
        .source
        .parent()
        .ok_or("Missing torrent source directory")?;
    let (r, episode, keepers) = shortlist(db, p.grab_id, root).await?;
    let unchanged = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        plan(state, db, r, episode, root, false),
    )
    .await
    .map_err(|_| "Timed out rechecking the installed episode")??;
    if !keepers.is_empty() || unchanged.0 != *p {
        return Err("Retirement, replacement or effective requirements changed".into());
    }
    Ok(())
}

pub(in super::super) async fn native(state: &AppState, p: &Plan) -> Result<(), String> {
    let root = p
        .source
        .parent()
        .ok_or("Missing torrent source directory")?;
    let (r, _, keepers) = shortlist(
        &mut *state.db.acquire().await.map_err(error)?,
        p.grab_id,
        root,
    )
    .await?;
    if !keepers.is_empty()
        || r.source != p.source.to_str().ok_or("Invalid retired path")?
        || r.hash != p.evidence["hash"]
    {
        return Err("The retired job's source changed".into());
    }
    exclude_retired(state, &r.candidate(root)).await
}
