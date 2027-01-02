//! Reopening a slot requires a cross-series content match, a verified
//! mislabeled special, or an identity-bound import from a different season.
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::Duration,
};

use sqlx::SqlitePool;

use super::preservation::stamp;
use crate::models::{config::Config, media_probe_cache, series};
use crate::services::{
    media::{self, EpisodeFile},
    media_info::{self, FileIdentity, MediaInfo},
    media_requirements::{self, Observed},
};

mod edition;
mod evidence;
pub(super) use evidence::distributed;
mod season;
mod special;

pub(super) const HOLD: &str = "Import protection: Episode identity check incomplete";
pub(crate) const MATCH: &str = "Audio, dialogue subtitles and video match";
const INCOMPLETE: &str = "The files could not be compared reliably.";

pub(super) struct Slot<'a> {
    pub folder: &'a str,
    pub files: &'a [EpisodeFile],
    pub episode: i32,
    pub allow_repair: bool,
    // At replacement time require exact ownership of the new source too.
    pub replacement: Option<(&'a str, bool)>,
}

fn regular(file: &EpisodeFile) -> bool {
    file.is_own_season()
        && file.episode_number > 0
        && !file.is_special
        && !file.is_multi_episode()
        && !media::is_stream_stub(&file.filename)
}

fn typical(mut times: Vec<f64>) -> Option<f64> {
    times.retain(|d| d.is_finite() && *d > 0.0);
    if times.len() < 3 {
        return None;
    }
    times.sort_by(f64::total_cmp);
    let median = times[times.len() / 2];
    (times.iter().filter(|d| near(**d, median)).count() * 4 >= times.len() * 3).then_some(median)
}

fn near(value: f64, expected: f64) -> bool {
    (value - expected).abs() <= expected * 0.1
}

fn suspicious(duration: f64, expected: f64) -> bool {
    duration >= 120.0 && duration < expected * 0.70 && expected - duration > 300.0
}

async fn checked(path: &Path) -> Option<FileIdentity> {
    if tokio::fs::canonicalize(path).await.ok()? != path {
        return None;
    }
    stamp(path).await.ok()
}

async fn cached(db: &SqlitePool, path: &Path) -> Option<MediaInfo> {
    let identity = checked(path).await?;
    let json = media_probe_cache::get_identified(db, path.to_str()?, &identity.cache_key()).await?;
    media_info::parse_probe_json(&json, identity, true).ok()
}

impl Slot<'_> {
    // Limit filesystem work on the import path. Missing probes and duplicate
    // slots cannot supply a vote. Never substitute the calendar default.
    async fn baseline(&self, db: &SqlitePool, root: &Path) -> Option<f64> {
        self.baseline_from(db, root, None).await
    }

    async fn baseline_from(
        &self,
        db: &SqlitePool,
        root: &Path,
        references: Option<&HashMap<i32, season::Installed>>,
    ) -> Option<f64> {
        let folder = root.join(self.folder);
        if !folder.starts_with(root) || folder == root {
            return None;
        }
        let mut neighbors: Vec<_> = self
            .files
            .iter()
            .filter(|f| regular(f) && f.episode_number != self.episode)
            .filter(|f| references.is_none_or(|r| r.contains_key(&f.episode_number)))
            .collect();
        if neighbors.len() < 3 {
            return None;
        }
        // Every edited slot in this pass uses the same independent sample.
        neighbors.sort_by_key(|f| {
            f.episode_number.abs_diff(if references.is_some() {
                0
            } else {
                self.episode
            })
        });
        let mut seen = HashSet::new();
        let mut times = Vec::new();
        for f in neighbors.into_iter().take(8) {
            let path = folder.join(&f.filename);
            if path.starts_with(&folder)
                && self
                    .files
                    .iter()
                    .filter(|other| other.holds(f.episode_number))
                    .count()
                    == 1
                && let Some(info) = cached(db, &path).await
                && let Some(time) = info.duration_seconds
            {
                if let Some(receipts) = references
                    && !receipts
                        .get(&f.episode_number)?
                        .current(&path, &info.identity)
                        .await
                {
                    continue;
                }
                if seen.insert(info.identity.cache_key()) {
                    times.push(time);
                }
            }
        }
        typical(times)
    }
}

struct Reference {
    path: PathBuf,
    identity: FileIdentity,
    title: String,
    episode: i32,
}

impl Reference {
    pub(super) async fn still_current(&self) -> bool {
        checked(&self.path).await.as_ref() == Some(&self.identity)
    }
}

async fn compare(
    db: &SqlitePool,
    root: &Path,
    slot: &Slot<'_>,
    file: &Path,
    identity: &FileIdentity,
    duration: f64,
) -> Result<Option<Reference>, &'static str> {
    let source = cached(db, file).await.ok_or(INCOMPLETE)?;
    if source.identity != *identity || source.duration_seconds != Some(duration) {
        return Err(INCOMPLETE);
    }
    let Some(tracks) = evidence::Tracks::select(&source) else {
        return Ok(None);
    };
    let root_str = root.to_str().ok_or(INCOMPLETE)?;
    // Duration limits the candidate set, including when another encode has
    // completely different file size and video codec. Revalidate each entry
    // against its current library folder, episode scan and disk identity.
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT path FROM media_probe_cache WHERE identity LIKE 'v2:%'
         AND substr(path,1,length(?))=?
         AND abs(CAST(CASE WHEN json_valid(probe_json) THEN json_extract(probe_json,'$.format.duration') END AS REAL)-?) <= 0.05
         ORDER BY path LIMIT 48"
    )
    .bind(root_str)
    .bind(root_str)
    .bind(duration)
    .fetch_all(db).await.map_err(|_|INCOMPLETE)?;
    if rows.is_empty() {
        return Ok(None);
    }
    let library = series::get_all(db).await.map_err(|_| INCOMPLETE)?;
    let mut scans = HashMap::new();
    let mut prefix = None;
    let mut probes = 0;
    let mut incomplete = rows.len() == 48;
    for row in rows {
        let path = PathBuf::from(row);
        let Ok(relative) = path.strip_prefix(root) else {
            continue;
        };
        if relative.starts_with(slot.folder)
            || relative.components().next() == Path::new(slot.folder).components().next()
        {
            continue;
        }
        let mut owners = library
            .iter()
            .filter(|s| !s.folder_name.is_empty() && relative.starts_with(&s.folder_name));
        let Some(owner) = owners.next() else { continue };
        if owners.next().is_some() {
            continue;
        }
        let Some(peer) = cached(db, &path).await else {
            continue;
        };
        if peer.identity == source.identity
            || !peer
                .duration_seconds
                .is_some_and(|v| (v - duration).abs() <= 0.05)
        {
            continue;
        }
        let Some(other) = evidence::Tracks::select(&peer) else {
            continue;
        };
        if let std::collections::hash_map::Entry::Vacant(entry) = scans.entry(owner.id) {
            entry.insert(
                media::scan_series_folder_for_import(root_str, owner.into())
                    .await
                    .map_err(|_| INCOMPLETE)?,
            );
        }
        let files = &scans[&owner.id];
        let Some(found) = files
            .iter()
            .find(|f| regular(f) && Path::new(&owner.folder_name).join(&f.filename) == relative)
        else {
            continue;
        };
        let episode = found.episode_number;
        if files.iter().filter(|f| f.holds(episode)).count() != 1 {
            continue;
        }
        if probes >= 16 {
            incomplete = true;
            break;
        }
        probes += 1;
        if prefix.is_none() {
            prefix = Some(
                evidence::audio(file, &tracks, true)
                    .await
                    .ok_or(INCOMPLETE)?,
            );
        }
        let Some(peer_prefix) = evidence::audio(&path, &other, true).await else {
            incomplete = true;
            continue;
        };
        if Some(peer_prefix) != prefix {
            continue;
        }
        let reference = Slot {
            folder: &owner.folder_name,
            files,
            episode,
            allow_repair: false,
            replacement: None,
        };
        if !reference
            .baseline(db, root)
            .await
            .is_some_and(|v| near(duration, v))
        {
            continue;
        }
        let Some(matches) = evidence::confirm((file, &tracks), (&path, &other), duration).await
        else {
            incomplete = true;
            continue;
        };
        if checked(file).await.as_ref() != Some(identity)
            || checked(&path).await.as_ref() != Some(&peer.identity)
        {
            return Err(INCOMPLETE);
        }
        if matches {
            return Ok(Some(Reference {
                path,
                identity: peer.identity,
                title: owner.title.clone(),
                episode,
            }));
        }
    }
    if incomplete {
        Err(INCOMPLETE)
    } else {
        Ok(None)
    }
}

enum Evidence {
    CrossSeries(Reference),
    Special(special::Source),
    Season(Box<season::Proof>),
}

pub(super) struct Conflict {
    evidence: Evidence,
    identity: FileIdentity,
    expected: f64,
}

impl Conflict {
    pub(super) fn explanation(&self) -> String {
        match &self.evidence {
            Evidence::CrossSeries(peer) => format!("{MATCH} {} E{:02} in another series", peer.title, peer.episode),
            Evidence::Season(p) if p.broadcast.is_some() => format!("The Director’s Cut has title cards for {} in a double-length file",p.name),
            Evidence::Season(p) => format!("The recorded release and original file name a different season ({})",p.name),
            Evidence::Special(_) => "The recorded import is a numbered special with video over twice the regular episode length".into(),
        }
    }

    pub(super) fn different_runtime(&self) -> bool {
        matches!(self.evidence, Evidence::Special(_))
            || matches!(&self.evidence, Evidence::Season(p) if p.broadcast.is_some())
    }

    pub(super) fn recovery_reason(&self) -> &'static str {
        if matches!(&self.evidence, Evidence::Season(p) if p.broadcast.is_some()) {
            "Replaced a Director’s Cut with a broadcast episode. The verified source and two timed title cards identified different episodes."
        } else if matches!(self.evidence, Evidence::Season(_)) {
            "Replaced a wrong-season episode. The import receipt, release and original file identified a different season."
        } else if self.different_runtime() {
            "Replaced a numbered special imported as a regular episode. The source receipt and video length confirmed the conflict."
        } else {
            "Replaced a file whose audio, subtitles and video matched another series."
        }
    }

    pub(super) async fn fits(&self, path: &Path, replacement: &Observed, slot: &Slot<'_>) -> bool {
        if let Evidence::Season(proof) = &self.evidence {
            let Some((listing, bound)) = slot.replacement else {
                return false;
            };
            if let Some(broadcast) = &proof.broadcast {
                if bound
                    || crate::services::release_numbering::directors_cut(&path.to_string_lossy())
                    || !proof
                        .titles
                        .edition_episode(listing, slot.episode, broadcast.season, false)
                    || !path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                        proof
                            .titles
                            .edition_episode(n, slot.episode, broadcast.season, false)
                    })
                {
                    return false;
                }
            } else if !bound
                && (!proof.titles.owns_episode(listing, slot.episode)
                    || !path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| proof.titles.owns_episode(n, slot.episode)))
            {
                return false;
            }
        }
        let Some(duration) = replacement.duration_seconds else {
            return false;
        };
        near(duration, self.expected)
            && (!self.different_runtime() || special::has_picture(path, duration).await)
    }

    pub(super) async fn still_current(&self, incumbent: &Path) -> bool {
        // Staging may outlive the worker evidence. Re-read it before
        // retirement, then make the filesystem identity the final check.
        let valid = match &self.evidence {
            Evidence::CrossSeries(peer) => peer.still_current().await,
            Evidence::Season(proof) => proof.installed.current(incumbent, &self.identity).await,
            Evidence::Special(_) => true,
        };
        valid && checked(incumbent).await.as_ref() == Some(&self.identity)
    }
}

impl Slot<'_> {
    pub(super) async fn inspect(
        &self,
        db: &SqlitePool,
        cfg: &Config,
        path: &Path,
        identity: &FileIdentity,
        duration: Option<f64>,
    ) -> Result<Option<Conflict>, String> {
        let finding = if self.allow_repair
            && self.files.iter().any(|f| {
                f.holds(self.episode)
                    && Path::new(&cfg.media_root)
                        .join(self.folder)
                        .join(&f.filename)
                        == path
            }) {
            season::findings(db, self.folder)
                .await?
                .remove(&self.episode)
        } else {
            None
        };
        self.inspect_with(db, cfg, path, identity, duration, finding.as_ref())
            .await
    }

    async fn inspect_with(
        &self,
        db: &SqlitePool,
        cfg: &Config,
        path: &Path,
        identity: &FileIdentity,
        duration: Option<f64>,
        finding: Option<&season::Finding>,
    ) -> Result<Option<Conflict>, String> {
        if let Some(finding) = finding {
            let evidence = async {
                let mut proof = finding.confirm(path, identity).await?;
                let root = tokio::fs::canonicalize(&cfg.media_root).await.ok()?;
                let mut owners = self.files.iter().filter(|f| f.holds(self.episode));
                let owner = owners.next()?;
                if !regular(owner)
                    || owners.next().is_some()
                    || root.join(self.folder).join(&owner.filename) != path
                    || checked(path).await.as_ref() != Some(identity)
                {
                    return None;
                }
                let expected = if let Some(catalog) = &proof.broadcast {
                    let expected = (*catalog
                        .baseline
                        .get_or_init(|| self.baseline_from(db, &root, Some(&catalog.references)))
                        .await)?;
                    let (a, b) = catalog
                        .verify(db, path, identity, expected, self.episode)
                        .await?;
                    proof.name = format!("broadcast E{a:02} and E{b:02}");
                    expected
                } else {
                    let expected = self.baseline(db, &root).await?;
                    near(duration?, expected).then_some(expected)?
                };
                Some(Conflict {
                    evidence: Evidence::Season(Box::new(proof)),
                    identity: identity.clone(),
                    expected,
                })
            }
            .await;
            return evidence.map(Some).ok_or_else(|| {
                format!("{HOLD}. Cannot prove the current season and file. Review this episode.")
            });
        }
        let Some(duration) = duration else {
            return Ok(None);
        };
        if self.files.len() < 3 || self.episode <= 0 || self.folder.is_empty() {
            return Ok(None);
        }
        let Ok(root) = tokio::fs::canonicalize(&cfg.media_root).await else {
            return Ok(None);
        };
        let Some(expected) = self.baseline(db, &root).await else {
            return Ok(None);
        };
        if self.allow_repair && special::abnormally_long(duration, expected) {
            // Only the installed slot can use the previous import's history.
            let mut owners = self.files.iter().filter(|f| f.holds(self.episode));
            if let Some(owner) = owners.next()
                && regular(owner)
                && owners.next().is_none()
                && root.join(self.folder).join(&owner.filename) == path
                && let Some(listing) =
                    special::confirmed(db, self, path, identity, duration).await?
            {
                return Ok(Some(Conflict {
                    evidence: Evidence::Special(listing),
                    identity: identity.clone(),
                    expected,
                }));
            }
            return Ok(None);
        }
        if !suspicious(duration, expected) {
            return Ok(None);
        }
        let reference = tokio::time::timeout(
            Duration::from_secs(120),
            compare(db, &root, self, path, identity, duration),
        )
        .await
        .map_err(|_| format!("{HOLD}. The comparison timed out."))?
        .map_err(|why| format!("{HOLD}. {why}"))?;
        Ok(reference.map(|reference| Conflict {
            evidence: Evidence::CrossSeries(reference),
            identity: identity.clone(),
            expected,
        }))
    }
}

#[derive(Default)]
pub(crate) struct SearchObservations {
    pub files: HashMap<i32, Observed>,
    excluded: HashMap<i32, special::Source>,
    season_repairs: HashMap<
        i32,
        (
            crate::services::release_numbering::SeasonTitles,
            Option<i32>,
        ),
    >,
}

impl SearchObservations {
    pub(crate) fn needs_repair(&self, episode: i32) -> bool {
        self.files
            .get(&episode)
            .is_some_and(|file| file.wrong_episode)
    }

    pub(crate) fn rejects_repair_source(
        &self,
        episode: i32,
        result: &crate::services::nyaa::SearchResult,
    ) -> bool {
        if let Some((titles, broadcast)) = self.season_repairs.get(&episode) {
            let pack = result.is_batch
                || result
                    .release_mapping
                    .as_ref()
                    .is_some_and(|m| m.bound_source().is_some());
            let eligible = match broadcast {
                Some(season) => {
                    !pack && titles.edition_episode(&result.title, episode, *season, false)
                }
                None => pack || titles.owns_episode(&result.title, episode),
            };
            if !eligible {
                return true;
            }
        }
        self.excluded
            .get(&episode)
            .is_some_and(|source| source.matches(result))
    }
}

// Explicit and scheduled automatic searches may identify a bad incumbent.
// Browsing, RSS evaluation and the usual target checks never decode media.
// The result only enables a search. Import obtains independent fresh proof.
pub(crate) async fn observe_for_search(
    db: &SqlitePool,
    cfg: &Config,
    folder: &str,
    files: &[EpisodeFile],
    requested: &[i32],
) -> SearchObservations {
    let mut observations = SearchObservations {
        files: media_requirements::observe_files(db, cfg, folder, files).await,
        ..Default::default()
    };
    let facts = &mut observations.files;
    let mut findings = match season::findings(db, folder).await {
        Ok(v) => v,
        Err(reason) => {
            tracing::warn!(%reason,folder,"Skipping upgrades without season ownership");
            facts.clear();
            return observations;
        }
    };
    findings.retain(|ep, _| files.iter().any(|f| f.holds(*ep)));
    let normal = typical(
        files
            .iter()
            .filter(|f| regular(f))
            .filter_map(|f| facts.get(&f.episode_number)?.duration_seconds)
            .collect(),
    );
    if cfg.recycle_bin_path.trim().is_empty() || facts.len() < 4 {
        for (ep, finding) in findings {
            finding.review(db, ep).await;
            facts.remove(&ep);
        }
        return observations;
    };
    for file in files.iter().filter(|f| regular(f)) {
        let episode = file.episode_number;
        let Some(value) = facts.get_mut(&episode) else {
            continue;
        };
        let finding = findings.remove(&episode);
        let edition = finding
            .as_ref()
            .is_some_and(season::Finding::edition_candidate);
        if edition && !requested.contains(&episode) {
            facts.remove(&episode);
            continue;
        }
        if normal.is_none() && !edition {
            if let Some(f) = finding {
                f.review(db, episode).await;
                facts.remove(&episode);
            }
            continue;
        }
        if finding.is_none()
            && !value.duration_seconds.is_some_and(|d| {
                normal.is_some_and(|n| suspicious(d, n) || special::abnormally_long(d, n))
            })
        {
            continue;
        }
        let path = Path::new(&cfg.media_root).join(folder).join(&file.filename);
        let Some(info) = cached(db, &path).await else {
            if let Some(f) = finding {
                f.review(db, episode).await;
                facts.remove(&episode);
            }
            continue;
        };
        let slot = Slot {
            folder,
            files,
            episode,
            allow_repair: true,
            replacement: None,
        };
        match slot
            .inspect_with(
                db,
                cfg,
                &path,
                &info.identity,
                value.duration_seconds,
                finding.as_ref(),
            )
            .await
        {
            Ok(Some(conflict)) => {
                tracing::warn!(episode, folder, reason = %conflict.explanation(), "Searching for a replacement for a mismatched episode");
                value.wrong_episode = true;
                if let Evidence::Special(listing) = conflict.evidence {
                    observations.excluded.insert(episode, listing);
                } else if let Evidence::Season(proof) = conflict.evidence {
                    let season = proof.broadcast.map(|catalog| catalog.season);
                    observations.excluded.insert(episode, proof.listing);
                    observations
                        .season_repairs
                        .insert(episode, (proof.titles, season));
                }
            }
            Err(reason) => {
                tracing::warn!(episode, folder, %reason, "Skipping upgrade while content identity is unresolved");
                if let Some(f) = finding {
                    f.review(db, episode).await;
                }
                facts.remove(&episode);
            }
            Ok(None) => {}
        }
    }
    // A missing probe or an overlapping range cannot authorize a repair.
    for (ep, finding) in findings {
        finding.review(db, ep).await;
        facts.remove(&ep);
    }
    observations
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn short_runtime_needs_a_consistent_baseline() {
        assert_eq!(typical(vec![1455.0, 1454.0]), None);
        assert_eq!(typical(vec![1455.0, 1454.0, 722.0, 721.0]), None);
        let expected = typical(vec![1455.0, 1454.9, 1455.2, 722.7]).unwrap();
        assert!(suspicious(722.7, expected));
        assert!(!suspicious(1320.0, expected));
        assert!(!suspicious(60.0, expected));
        assert!(!suspicious(260.0, 480.0));
    }

    #[tokio::test]
    async fn changing_either_file_invalidates_the_comparison() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().canonicalize().unwrap();
        let current = dir.join("old.mkv");
        let peer = dir.join("other.mkv");
        for changed in [&current, &peer] {
            std::fs::write(&current, b"old").unwrap();
            std::fs::write(&peer, b"peer").unwrap();
            let conflict = Conflict {
                evidence: Evidence::CrossSeries(Reference {
                    path: peer.clone(),
                    identity: stamp(&peer).await.unwrap(),
                    title: "Peer".into(),
                    episode: 1,
                }),
                identity: stamp(&current).await.unwrap(),
                expected: 1455.0,
            };
            assert!(conflict.still_current(&current).await);
            std::fs::write(changed, b"a different version").unwrap();
            assert!(!conflict.still_current(&current).await);
        }
    }
}
