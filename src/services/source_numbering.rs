//! Finite source-numbering domains and exact-source review evidence.
//! A source title or a library offset cannot create a source decision.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use crate::models::{metadata_cache, series};
use crate::services::anilist::{AnimeDetail, MAX_PLAUSIBLE_EPISODES};
use crate::services::episode_mapping::{self, MappedFile, MappingRule};
use crate::services::{
    anibridge, anime_relations, auto_search, library_link, media, post_processing,
};

#[cfg(test)]
#[path = "source_numbering_tests.rs"]
pub(crate) mod tests;

#[path = "source_numbering_auto.rs"]
pub mod automatic;
#[path = "source_numbering_loader.rs"]
pub(crate) mod loader;
#[path = "source_numbering_named_pack.rs"]
mod named_pack;
#[path = "source_numbering_prologue.rs"]
mod prologue;
pub(crate) use named_pack::names_owner as publication_names_owner;

fn fail(message: &str) -> String {
    format!("Episode mapping: {message}")
}

pub(crate) fn normalized_hash(hash: &str) -> Result<String, String> {
    if hash.len() != 40 || !hash.bytes().all(|ch| ch.is_ascii_hexdigit()) {
        return Err(fail("a source decision needs an exact BT v1 infohash"));
    }
    Ok(hash.to_ascii_lowercase())
}

fn fingerprint(value: &impl Serialize) -> Result<String, String> {
    serde_json::to_vec(value)
        .map(|bytes| hex::encode(Sha256::digest(bytes)))
        .map_err(|error| fail(&format!("cannot encode source evidence: {error}")))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DomainEntry {
    pub anilist_id: i64,
    pub title: String,
    pub format: String,
    pub episodes: Option<i32>,
    /// Canonical episodes covered by a valid directional provider plan.
    /// None means no provider episode plan is declared for this entry.
    pub provider_episodes: Option<Vec<i32>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceDomain {
    pub version: u32,
    pub root_anilist_id: i64,
    pub root_title: String,
    pub root_aliases: Vec<String>,
    pub source_season: i32,
    pub rules: Vec<MappingRule>,
    pub entries: Vec<DomainEntry>,
    pub rules_fingerprint: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct DomainChoice {
    pub root_anilist_id: i64,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BoundFile {
    pub name: String,
    pub source_first: i32,
    pub source_last: i32,
    pub source_season: Option<i32>,
    pub target_first: i32,
    pub target_last: i32,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReviewFile {
    pub name: String,
    pub source_first: Option<i32>,
    pub source_last: Option<i32>,
    pub target_anilist_id: Option<i64>,
    pub target_first: Option<i32>,
    pub target_last: Option<i32>,
    pub eligible: bool,
    pub reason: String,
}

/// Construct this from server-fetched, same-hash published filenames.
/// Confirmation must refetch/rebuild and compare fingerprint; never accept
/// a client-supplied domain or file manifest as review evidence.
#[derive(Clone, Debug, Serialize)]
pub struct ReviewPreview {
    pub info_hash: String,
    pub root_anilist_id: i64,
    pub root_title: String,
    pub target_anilist_id: i64,
    pub target_title: String,
    pub fingerprint: String,
    pub files: Vec<ReviewFile>,
    domain: SourceDomain,
    published_files: Vec<String>,
    #[serde(skip)]
    parsing: FileParsing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileParsing {
    Standard,
    UniqueReceipt,
    NativeRange,
}

impl FileParsing {
    fn for_proof(evidence: Option<&ProofProvenance>) -> Self {
        match evidence {
            Some(ProofProvenance::NativeEntryPack { .. }) => Self::NativeRange,
            Some(ProofProvenance::AutomaticUnique { .. }) => Self::UniqueReceipt,
            _ => Self::Standard,
        }
    }

    // Only a stopped, range-bound manifest can supply context for a bare
    // bracket number. Keep the original paths in fingerprints and priorities.
    fn bracket_path(self, path: &str, domain: &SourceDomain) -> Option<String> {
        if self != Self::NativeRange {
            return None;
        }
        let basename = Path::new(path).file_name()?.to_str()?;
        let (stem, extension) = basename.rsplit_once('.')?;
        let (prefix, number) = stem.strip_suffix(']')?.rsplit_once('[')?;
        let title = prefix.strip_suffix(['_', ' '])?;
        if title.is_empty()
            || title.contains(['[', ']', '(', ')', '{', '}'])
            || !(1..=3).contains(&number.len())
            || !number.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let heading = title.replace('_', " ");
        if !domain
            .root_aliases
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(&heading))
        {
            return None;
        }
        let parent = path.strip_suffix(basename)?;
        Some(format!("{parent}{heading} - {number}.{extension}"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProofOrigin {
    HumanReviewed,
    AutomaticUnique,
    AutomaticEntryPack,
    AutomaticNamedPack,
    AutomaticProloguePack,
}

impl ProofOrigin {
    pub(crate) fn is_automatic(self) -> bool {
        self != Self::HumanReviewed
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct AutomaticEvidence {
    pub verifier_version: u32,
    pub scope_fingerprint: String,
    pub publication_url: String,
}

impl AutomaticEvidence {
    fn valid(&self) -> bool {
        self.verifier_version == 1
            && self.scope_fingerprint.len() == 64
            && self
                .scope_fingerprint
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            && crate::services::nyaa::view_page_url(&self.publication_url).as_deref()
                == Some(self.publication_url.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(tag = "origin", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProofProvenance {
    AutomaticUnique {
        evidence: AutomaticEvidence,
    },
    AutomaticEntryPack {
        verifier_version: u32,
        publication_url: String,
    },
    /// Full file list read from a new, stopped metadata-only job. The
    /// advertised range can be smaller than the catalogued season.
    NativeEntryPack {
        verifier_version: u32,
        first: i32,
        last: i32,
    },
    AutomaticProloguePack {
        evidence: AutomaticEvidence,
    },
    AutomaticNamedPack {
        evidence: NamedPackEvidence,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct NamedPackEvidence {
    verifier_version: u32,
    publication_url: String,
    publication_title: String,
    episode_titles: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct BoundSourceProof {
    pub version: u32,
    pub info_hash: String,
    pub target_anilist_id: i64,
    pub domain: SourceDomain,
    pub publication_fingerprint: String,
    pub published_files: Vec<String>,
    pub selected_files: Vec<BoundFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ProofProvenance>,
}

pub async fn domain_choices(
    db: &SqlitePool,
    target_anilist_id: i64,
) -> Result<Vec<DomainChoice>, String> {
    let mut choices = Vec::new();
    for root in anime_relations::finite_source_roots(target_anilist_id) {
        if let Ok(detail) = cached_detail(db, root).await {
            choices.push(DomainChoice {
                root_anilist_id: root,
                title: display_title(&detail),
            });
        }
    }
    Ok(choices)
}

fn display_title(detail: &AnimeDetail) -> String {
    if detail.title_english.is_empty() {
        detail.title_romaji.clone()
    } else {
        detail.title_english.clone()
    }
}

async fn cached_detail(db: &SqlitePool, id: i64) -> Result<AnimeDetail, String> {
    let tracked = series::get_by_anilist_id(db, id)
        .await
        .map_err(|error| error.to_string())?;
    let cached = matching_snapshot(db, id, tracked.map(|row| row.id)).await?;
    if cached.is_stale {
        return Err(fail(
            "source metadata identity is missing, changed, or stale",
        ));
    }
    Ok(cached.detail)
}

async fn matching_snapshot(
    db: &SqlitePool,
    id: i64,
    series_id: Option<i64>,
) -> Result<metadata_cache::CachedSeriesMetadata, String> {
    let mut cached = metadata_cache::get_by_provider_id(db, id)
        .await
        .map_err(|error| error.to_string())?;
    if let Some(series_id) = series_id {
        let tracked = metadata_cache::get_by_series_id(db, series_id)
            .await
            .map_err(|error| error.to_string())?;
        if tracked.as_ref().is_some_and(|tracked| {
            cached
                .as_ref()
                .is_none_or(|provider| tracked.cached_at > provider.cached_at)
        }) {
            cached = tracked;
        }
    }
    let cached = cached.ok_or_else(|| fail(&format!("AniList {id} needs cached metadata")))?;
    if cached.provider_id != id || cached.detail.id != id {
        return Err(fail(
            "source metadata identity is missing, changed, or stale",
        ));
    }
    Ok(cached)
}

pub async fn load_domain(db: &SqlitePool, root_anilist_id: i64) -> Result<SourceDomain, String> {
    let root = cached_detail(db, root_anilist_id).await?;
    let count = root
        .episodes
        .filter(|count| (1..=MAX_PLAUSIBLE_EPISODES).contains(count))
        .ok_or_else(|| fail("the source root needs a finite authoritative episode count"))?;
    let mut rules = anime_relations::finite_source_rules(root_anilist_id)?;
    rules.push(MappingRule {
        source_first: 1,
        source_last: count,
        target_entry: root_anilist_id,
        target_first: 1,
    });
    rules.sort_by_key(|rule| {
        (
            rule.source_first,
            rule.source_last,
            rule.target_entry,
            rule.target_first,
        )
    });
    rules.dedup();
    let ids: BTreeSet<_> = rules.iter().map(|rule| rule.target_entry).collect();
    let mut entries = Vec::new();
    for id in ids {
        let detail = if id == root_anilist_id {
            root.clone()
        } else {
            cached_detail(db, id).await?
        };
        let provider_episodes = if detail.id_mal.is_some_and(|id| id > 0) {
            anibridge::mal_episode_plan(id, detail.id_mal)
                .await?
                .map(|plan| plan.source_slots().map(|slots| slots.into_keys().collect()))
                .transpose()?
        } else {
            None
        };
        entries.push(DomainEntry {
            anilist_id: id,
            title: display_title(&detail),
            format: detail.format,
            episodes: detail.episodes,
            provider_episodes,
        });
    }
    let mut domain = SourceDomain {
        version: 1,
        root_anilist_id,
        root_title: display_title(&root),
        root_aliases: auto_search::collect_aliases(&root),
        source_season: auto_search::infer_season_from_detail(&root).max(1),
        rules,
        entries,
        rules_fingerprint: String::new(),
    };
    domain.rules_fingerprint = domain.content_fingerprint()?;
    domain.validate()?;
    Ok(domain)
}

pub fn prepare_review(
    domain: SourceDomain,
    info_hash: &str,
    published_files: &[String],
    target_anilist_id: i64,
) -> Result<ReviewPreview, String> {
    prepare_review_inner(
        domain,
        info_hash,
        published_files,
        target_anilist_id,
        None,
        FileParsing::Standard,
    )
}

fn prepare_unique_review(
    domain: SourceDomain,
    info_hash: &str,
    published_files: &[String],
    target_anilist_id: i64,
) -> Result<ReviewPreview, String> {
    prepare_review_inner(
        domain,
        info_hash,
        published_files,
        target_anilist_id,
        None,
        FileParsing::UniqueReceipt,
    )
}

fn prepare_review_inner(
    domain: SourceDomain,
    info_hash: &str,
    published_files: &[String],
    target_anilist_id: i64,
    named: Option<&NamedPackEvidence>,
    parsing: FileParsing,
) -> Result<ReviewPreview, String> {
    domain.validate()?;
    let info_hash = normalized_hash(info_hash)?;
    let target = domain
        .entries
        .iter()
        .find(|entry| entry.anilist_id == target_anilist_id)
        .ok_or_else(|| fail("the selected entry is outside this finite source domain"))?;
    if published_files.is_empty() || published_files.len() > 4096 {
        return Err(fail("source file evidence is empty or exceeds its limit"));
    }
    let mut published_files = published_files.to_vec();
    published_files.sort();
    let mut names = HashSet::new();
    for name in &published_files {
        post_processing::validate_relative_path_fragment(name)?;
        if name.len() > 4096 || !names.insert(name) {
            return Err(fail("source filenames are too long or duplicated"));
        }
    }
    let digest = if let Some(evidence) = named {
        fingerprint(&(
            2,
            &info_hash,
            &domain,
            &published_files,
            target_anilist_id,
            evidence,
        ))?
    } else {
        fingerprint(&(1, &info_hash, &domain, &published_files, target_anilist_id))?
    };
    let files = published_files
        .iter()
        .map(|name| review_file(&domain, name, target_anilist_id, named, parsing))
        .collect();
    Ok(ReviewPreview {
        info_hash,
        root_anilist_id: domain.root_anilist_id,
        root_title: domain.root_title.clone(),
        target_anilist_id,
        target_title: target.title.clone(),
        fingerprint: digest,
        files,
        domain,
        published_files,
        parsing,
    })
}

impl SourceDomain {
    fn content_fingerprint(&self) -> Result<String, String> {
        fingerprint(&(
            self.version,
            self.root_anilist_id,
            &self.root_title,
            &self.root_aliases,
            self.source_season,
            &self.rules,
            &self.entries,
        ))
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.version != 1
            || self.root_anilist_id <= 0
            || !(1..=99).contains(&self.source_season)
            || self.root_aliases.is_empty()
            || self.rules.is_empty()
            || self.rules.len() > 1024
            || self.rules_fingerprint != self.content_fingerprint()?
        {
            return Err(fail("invalid finite source-domain evidence"));
        }
        let mut ids = HashSet::new();
        for entry in &self.entries {
            if entry.anilist_id <= 0
                || !ids.insert(entry.anilist_id)
                || entry
                    .episodes
                    .is_some_and(|count| !(1..=MAX_PLAUSIBLE_EPISODES).contains(&count))
            {
                return Err(fail("invalid source-domain owner metadata"));
            }
            if let Some(episodes) = &entry.provider_episodes
                && (episodes.windows(2).any(|pair| pair[0] >= pair[1])
                    || episodes
                        .iter()
                        .any(|episode| !(1..=MAX_PLAUSIBLE_EPISODES).contains(episode)))
            {
                return Err(fail("invalid canonical provider episode evidence"));
            }
        }
        if !ids.contains(&self.root_anilist_id) {
            return Err(fail("source root metadata is unavailable"));
        }
        for rule in &self.rules {
            episode_mapping::resolve_episode(&[*rule], rule.source_first)
                .map_err(|error| error.to_string())?;
            episode_mapping::resolve_episode(&[*rule], rule.source_last)
                .map_err(|error| error.to_string())?;
            let entry = self
                .entries
                .iter()
                .find(|entry| entry.anilist_id == rule.target_entry)
                .ok_or_else(|| fail("source rule has no verified destination metadata"))?;
            for raw in rule.source_first..=rule.source_last {
                let mapped = episode_mapping::resolve_episode(&self.rules, raw)
                    .map_err(|error| error.to_string())?;
                if entry.episodes.is_some_and(|count| {
                    rule.target_first + rule.source_last - rule.source_first > count
                }) || mapped.entry == 0
                {
                    return Err(fail("source rule exceeds the destination metadata bounds"));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum SourceTitleCheck {
    Legacy,
    ResolveUnique,
    ConsiderReset,
    ValidateUniqueReceipt,
}

fn mapped_special_title(
    domain: &SourceDomain,
    span: media::EpisodeSpan,
    heading: &str,
) -> Option<bool> {
    let names_entry = |entry: &DomainEntry| {
        crate::services::release_numbering::source_identity_name(&entry.title, false).as_deref()
            == Ok(heading)
    };
    let owner = domain.entries.iter().find(|entry| {
        entry.anilist_id != domain.root_anilist_id
            && matches!(entry.format.as_str(), "OVA" | "SPECIAL")
            && names_entry(entry)
    })?;
    Some(
        owner.episodes.is_some_and(|count| span.first > count)
            && !domain
                .entries
                .iter()
                .any(|entry| entry.anilist_id != owner.anilist_id && names_entry(entry))
            && episode_mapping::resolve_file(&domain.rules, span.first, span.last)
                .is_ok_and(|mapped| mapped.entry == owner.anilist_id),
    )
}

fn validate_source_file_identity(
    domain: &SourceDomain,
    name: &str,
    span: media::EpisodeSpan,
    season: Option<i32>,
    title_check: SourceTitleCheck,
) -> Result<(), String> {
    let basename = Path::new(name)
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| fail("invalid source filename"))?;
    if season.is_some_and(|season| season != domain.source_season) {
        return Err(fail("file names another source season"));
    }
    for component in Path::new(name)
        .parent()
        .into_iter()
        .flat_map(Path::components)
    {
        let folder = component
            .as_os_str()
            .to_str()
            .ok_or_else(|| fail("invalid source folder"))?;
        if crate::services::release_numbering::validated_source_folder_season(folder)?
            .is_some_and(|season| season != domain.source_season)
        {
            return Err(fail("folder names another source season"));
        }
        let parts = auto_search::part_cour_numbers(folder);
        let expected: HashSet<_> = domain
            .root_aliases
            .iter()
            .flat_map(|alias| auto_search::part_cour_numbers(alias))
            .collect();
        if !parts.is_empty() && parts != expected {
            return Err(fail("folder names another Part/Cour source"));
        }
    }
    let root = domain
        .entries
        .iter()
        .find(|entry| entry.anilist_id == domain.root_anilist_id)
        .ok_or_else(|| fail("missing source owner"))?;
    if media::is_non_episodic_file(&basename.to_ascii_lowercase())
        || (media::is_tv_format(&root.format)
            && (span.special || media::path_names_specials(Path::new(name))))
    {
        return Err(fail("extra or special outside the main source domain"));
    }
    let strict_heading = match title_check {
        SourceTitleCheck::Legacy => None,
        SourceTitleCheck::ResolveUnique | SourceTitleCheck::ConsiderReset => Some(
            crate::services::release_numbering::source_identity_name(basename, true)?,
        ),
        SourceTitleCheck::ValidateUniqueReceipt => {
            crate::services::release_numbering::source_identity_name(basename, true).ok()
        }
    };
    // Continuously numbered files can name the exact special they map to.
    // A local episode number cannot use that heading to claim a TV slot.
    let mapped_special = strict_heading
        .as_deref()
        .and_then(|heading| mapped_special_title(domain, span, heading));
    if mapped_special == Some(false) && matches!(title_check, SourceTitleCheck::ResolveUnique) {
        return Err(fail(
            "file names a special outside its verified source interval",
        ));
    }
    // Previously saved selections still validate against their original root
    // alias. A new acquisition must establish uniqueness again.
    if mapped_special != Some(true) {
        let title = library_link::extract_anime_title(basename)
            .map(|title| auto_search::normalize_title(&title))
            .ok_or_else(|| fail("file has no verifiable source title"))?;
        let exact_numbered_season = season == Some(domain.source_season)
            && strict_heading.as_ref().is_some_and(|heading| {
                domain.root_aliases.iter().any(|alias| {
                    crate::services::release_numbering::explicit_season_alias(alias).is_some_and(
                        |(number, name)| number == domain.source_season && name == *heading,
                    )
                })
            });
        if !exact_numbered_season
            && !domain
                .root_aliases
                .iter()
                .any(|alias| auto_search::normalize_title(alias) == title)
        {
            return Err(fail("file does not name the full canonical source root"));
        }
        if !exact_numbered_season
            && matches!(
                title_check,
                SourceTitleCheck::ResolveUnique | SourceTitleCheck::ConsiderReset
            )
            && let Some(heading) = strict_heading
            && !domain.root_aliases.iter().any(|alias| {
                crate::services::release_numbering::source_identity_name(alias, false).as_ref()
                    == Ok(&heading)
            })
        {
            return Err(fail(
                "full source title does not match the canonical root identity",
            ));
        }
    }
    let source_parts = auto_search::part_cour_numbers(basename);
    let root_parts: HashSet<_> = domain
        .root_aliases
        .iter()
        .flat_map(|alias| auto_search::part_cour_numbers(alias))
        .collect();
    if !source_parts.is_empty() && source_parts != root_parts {
        return Err(fail("file names another Part/Cour source identity"));
    }
    Ok(())
}

fn review_file(
    domain: &SourceDomain,
    name: &str,
    target: i64,
    named: Option<&NamedPackEvidence>,
    parsing: FileParsing,
) -> ReviewFile {
    let mut row = ReviewFile {
        name: name.into(),
        source_first: None,
        source_last: None,
        target_anilist_id: None,
        target_first: None,
        target_last: None,
        eligible: false,
        reason: String::new(),
    };
    let result = (|| -> Result<MappedFile, String> {
        if !post_processing::is_video_file(name) {
            return Err(fail("not an importable video"));
        }
        let numbered = parsing.bracket_path(name, domain);
        let parsed = numbered.as_deref().unwrap_or(name);
        let basename = Path::new(parsed)
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| fail("invalid source filename"))?;
        let (span, season) =
            crate::services::release_numbering::validated_source_file_span(basename)?;
        row.source_first = Some(span.first);
        row.source_last = Some(span.last);
        if let Some(evidence) = named {
            named_pack::verify_filename(domain, name, span, season, evidence)?;
        } else {
            let title_check = if parsing == FileParsing::UniqueReceipt {
                SourceTitleCheck::ValidateUniqueReceipt
            } else {
                SourceTitleCheck::Legacy
            };
            validate_source_file_identity(domain, parsed, span, season, title_check)?;
        }
        let mapped = episode_mapping::resolve_file(&domain.rules, span.first, span.last)
            .map_err(|error| error.to_string())?;
        let owner = domain
            .entries
            .iter()
            .find(|entry| entry.anilist_id == mapped.entry)
            .ok_or_else(|| fail("unknown canonical destination"))?;
        if let Some(provider) = &owner.provider_episodes
            && (mapped.first..=mapped.last).any(|episode| !provider.contains(&episode))
        {
            return Err(fail(
                "provider evidence does not cover this canonical episode",
            ));
        }
        Ok(mapped)
    })();
    match result {
        Ok(mapped) => {
            row.target_anilist_id = Some(mapped.entry);
            row.target_first = Some(mapped.first);
            row.target_last = Some(mapped.last);
            row.eligible = mapped.entry == target;
            row.reason = if row.eligible {
                "Verified finite source mapping".into()
            } else {
                "Belongs to another release".into()
            };
        }
        Err(error) => row.reason = error,
    }
    row
}

impl ReviewPreview {
    pub fn confirm(&self, selected_names: &[String]) -> Result<BoundSourceProof, String> {
        if selected_names.is_empty() {
            return Err(fail("select at least one verified source file"));
        }
        let mut selected = Vec::new();
        let mut names = HashSet::new();
        let mut destinations = HashSet::new();
        let mut offsets = HashSet::new();
        let mut seasons = HashSet::new();
        for name in selected_names {
            if !names.insert(name) {
                return Err(fail("duplicate selected source file"));
            }
            let row = self
                .files
                .iter()
                .find(|file| file.name == *name && file.eligible)
                .ok_or_else(|| fail("a selected file has no verified mapping to this entry"))?;
            let numbered = self.parsing.bracket_path(name, &self.domain);
            let parsed = numbered.as_deref().unwrap_or(name);
            let basename = Path::new(parsed)
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| fail("invalid source filename"))?;
            let (span, season) =
                crate::services::release_numbering::validated_source_file_span(basename)?;
            if let Some(season) = season {
                seasons.insert(season);
            }
            let (first, last) = row
                .target_first
                .zip(row.target_last)
                .ok_or_else(|| fail("missing target range"))?;
            for episode in first..=last {
                if !destinations.insert(episode) {
                    return Err(fail("selected files overlap a canonical episode"));
                }
            }
            offsets.insert(span.first - first);
            selected.push(BoundFile {
                name: name.clone(),
                source_first: span.first,
                source_last: span.last,
                source_season: season,
                target_first: first,
                target_last: last,
            });
        }
        if offsets.len() != 1 || seasons.len() > 1 {
            return Err(fail("selected files mix source numbering schemes"));
        }
        selected.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(BoundSourceProof {
            version: 1,
            info_hash: self.info_hash.clone(),
            target_anilist_id: self.target_anilist_id,
            domain: self.domain.clone(),
            publication_fingerprint: self.fingerprint.clone(),
            published_files: self.published_files.clone(),
            selected_files: selected,
            provenance: None,
        })
    }
}

impl BoundSourceProof {
    pub(crate) fn publication_url(&self) -> Option<&str> {
        match self.provenance.as_ref()? {
            ProofProvenance::AutomaticUnique { evidence }
            | ProofProvenance::AutomaticProloguePack { evidence } => {
                Some(&evidence.publication_url)
            }
            ProofProvenance::AutomaticEntryPack {
                publication_url, ..
            } => Some(publication_url),
            ProofProvenance::AutomaticNamedPack { evidence } => Some(&evidence.publication_url),
            ProofProvenance::NativeEntryPack { .. } => None,
        }
    }

    pub(crate) fn for_entry_pack(
        domain: SourceDomain,
        info_hash: &str,
        published_files: &[String],
        publication_url: &str,
        episode: i32,
    ) -> Result<Self, String> {
        Self::entry_selection(
            domain,
            info_hash,
            published_files,
            episode,
            ProofProvenance::AutomaticEntryPack {
                verifier_version: 1,
                publication_url: publication_url.to_string(),
            },
        )
    }

    pub(crate) fn for_native_range(
        domain: SourceDomain,
        info_hash: &str,
        files: &[String],
        episode: i32,
        (first, last): (i32, i32),
    ) -> Result<Self, String> {
        Self::entry_selection(
            domain,
            info_hash,
            files,
            episode,
            ProofProvenance::NativeEntryPack {
                verifier_version: 1,
                first,
                last,
            },
        )
    }

    fn entry_selection(
        domain: SourceDomain,
        info_hash: &str,
        published_files: &[String],
        episode: i32,
        evidence: ProofProvenance,
    ) -> Result<Self, String> {
        let owner = domain.root_anilist_id;
        let preview = prepare_review_inner(
            domain,
            info_hash,
            published_files,
            owner,
            None,
            FileParsing::for_proof(Some(&evidence)),
        )?;
        let selected: Vec<_> = preview
            .files
            .iter()
            .filter(|file| {
                file.eligible
                    && file.target_first == Some(episode)
                    && file.target_last == Some(episode)
            })
            .map(|file| file.name.clone())
            .collect();
        if selected.len() != 1 {
            return Err(fail("entry pack does not identify one exact wanted file"));
        }
        let mut proof = preview.confirm(&selected)?;
        proof.version = 2;
        proof.provenance = Some(evidence);
        proof.validate()?;
        Ok(proof)
    }

    pub fn origin(&self) -> Result<ProofOrigin, String> {
        match (self.version, &self.provenance) {
            (1, None) => Ok(ProofOrigin::HumanReviewed),
            (2, Some(ProofProvenance::AutomaticUnique { evidence })) if evidence.valid() => {
                Ok(ProofOrigin::AutomaticUnique)
            }
            (2, Some(ProofProvenance::AutomaticProloguePack { evidence })) if evidence.valid() => {
                Ok(ProofOrigin::AutomaticProloguePack)
            }
            (
                2,
                Some(ProofProvenance::AutomaticEntryPack {
                    verifier_version: 1,
                    publication_url,
                }),
            ) if crate::services::nyaa::view_page_url(publication_url).as_deref()
                == Some(publication_url.as_str()) =>
            {
                Ok(ProofOrigin::AutomaticEntryPack)
            }
            (
                2,
                Some(ProofProvenance::NativeEntryPack {
                    verifier_version: 1,
                    ..
                }),
            ) => Ok(ProofOrigin::AutomaticEntryPack),
            (2, Some(ProofProvenance::AutomaticNamedPack { evidence }))
                if evidence.verifier_version == 1
                    && crate::services::nyaa::view_page_url(&evidence.publication_url)
                        .as_deref()
                        == Some(evidence.publication_url.as_str()) =>
            {
                Ok(ProofOrigin::AutomaticNamedPack)
            }
            _ => Err(fail("unsupported source-proof version or origin")),
        }
    }

    pub fn same_geometry(&self, other: &Self) -> bool {
        self.info_hash == other.info_hash
            && self.target_anilist_id == other.target_anilist_id
            && self.domain == other.domain
            && self.publication_fingerprint == other.publication_fingerprint
            && self.published_files == other.published_files
            && self.selected_files == other.selected_files
    }

    /// A picker can narrow a reviewed release, never expand its assignment.
    pub fn narrow_to(&self, selected_names: &[String]) -> Result<Self, String> {
        self.validate()?;
        let names: HashSet<_> = selected_names.iter().map(String::as_str).collect();
        if names.is_empty() || names.len() != selected_names.len() {
            return Err(fail("a narrowed source selection is empty or duplicated"));
        }
        let mut narrowed = self.clone();
        narrowed
            .selected_files
            .retain(|file| names.contains(file.name.as_str()));
        if narrowed.selected_files.len() != names.len() {
            return Err(fail("a narrowed selection adds an unreviewed source file"));
        }
        narrowed.validate()?;
        Ok(narrowed)
    }

    pub fn is_within_review(&self, reviewed: &Self) -> bool {
        self.validate().is_ok()
            && reviewed.validate().is_ok()
            && self.version == reviewed.version
            && self.provenance == reviewed.provenance
            && self.info_hash == reviewed.info_hash
            && self.target_anilist_id == reviewed.target_anilist_id
            && self.domain == reviewed.domain
            && self.publication_fingerprint == reviewed.publication_fingerprint
            && self.published_files == reviewed.published_files
            && self
                .selected_files
                .iter()
                .all(|file| reviewed.selected_files.contains(file))
    }

    pub fn validate(&self) -> Result<(), String> {
        let origin = self.origin()?;
        let named = match &self.provenance {
            Some(ProofProvenance::AutomaticNamedPack { evidence }) => Some(evidence),
            _ => None,
        };
        let preview = prepare_review_inner(
            self.domain.clone(),
            &self.info_hash,
            &self.published_files,
            self.target_anilist_id,
            named,
            FileParsing::for_proof(self.provenance.as_ref()),
        )?;
        if let Some(evidence) = named {
            named_pack::complete_selection(&preview, evidence)?;
        }
        if origin == ProofOrigin::AutomaticProloguePack {
            let allowed = prologue::complete_selection(&preview)?;
            if self
                .selected_files
                .iter()
                .any(|f| !allowed.contains(&f.name))
            {
                return Err(fail("extra selected outside the verified prologue pack"));
            }
        }
        let names: Vec<_> = self
            .selected_files
            .iter()
            .map(|file| file.name.clone())
            .collect();
        if !preview.confirm(&names)?.same_geometry(self) {
            return Err(fail("saved source proof differs from its publication"));
        }
        if origin == ProofOrigin::AutomaticEntryPack {
            let owner = &self.domain.entries[0];
            let count = owner.episodes.unwrap_or_default();
            if self.target_anilist_id != self.domain.root_anilist_id
                || self.domain.entries.len() != 1
                || self.domain.rules
                    != [MappingRule {
                        source_first: 1,
                        source_last: count,
                        target_entry: self.target_anilist_id,
                        target_first: 1,
                    }]
                || self.selected_files.len() != 1
                || self.episodes().len() != 1
            {
                return Err(fail(
                    "entry-pack proof must bind one file in a single entry",
                ));
            }
            let mut episodes = BTreeSet::new();
            let mut bracketed = None;
            let native_range = match self.provenance {
                Some(ProofProvenance::NativeEntryPack { first, last, .. }) => {
                    if !crate::services::release_numbering::valid_pack_bounds(first, last, count) {
                        return Err(fail("invalid native episode range"));
                    }
                    Some((first, last))
                }
                _ => None,
            };
            for file in preview.files.iter().filter(|file| {
                auto_search::main_video_file(
                    Path::new(&file.name),
                    media::is_tv_format(&owner.format),
                )
            }) {
                let Some(episode) = file.target_first else {
                    return Err(fail("entry-pack proof has an unresolved episode file"));
                };
                if !file.eligible || file.target_last != Some(episode) || !episodes.insert(episode)
                {
                    return Err(fail("entry-pack proof has conflicting episode files"));
                }
                if native_range.is_some() {
                    let numbered = preview.parsing.bracket_path(&file.name, &self.domain);
                    let parsed = numbered.as_deref().unwrap_or(&file.name);
                    // A terminal [05] is evidence only when every main file
                    // follows that convention. A stray bracket could be a tag
                    // contradicting an otherwise valid dash or SxxExx number.
                    let uses_brackets = numbered.is_some();
                    if *bracketed.get_or_insert(uses_brackets) != uses_brackets {
                        return Err(fail(
                            "entry pack mixes bracket and ordinary episode numbers",
                        ));
                    }
                    let basename = Path::new(parsed)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .ok_or_else(|| fail("invalid entry pack filename"))?;
                    let (span, season) =
                        crate::services::release_numbering::validated_source_file_span(basename)?;
                    validate_source_file_identity(
                        &self.domain,
                        parsed,
                        span,
                        season,
                        SourceTitleCheck::ResolveUnique,
                    )?;
                }
            }
            let (first, last) = native_range.unwrap_or((1, count));
            if count < 2 || episodes.into_iter().ne(first..=last) {
                return Err(fail("entry-pack proof has incomplete episode coverage"));
            }
        }
        Ok(())
    }

    pub fn episodes(&self) -> Vec<i32> {
        self.selected_files
            .iter()
            .flat_map(|file| file.target_first..=file.target_last)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub fn source_span(&self) -> Result<(i32, i32, i32), String> {
        self.validate()?;
        let first = self
            .selected_files
            .iter()
            .map(|file| file.source_first)
            .min()
            .ok_or_else(|| fail("empty source proof"))?;
        let last = self
            .selected_files
            .iter()
            .map(|file| file.source_last)
            .max()
            .ok_or_else(|| fail("empty source proof"))?;
        let offset = self.selected_files[0].source_first - self.selected_files[0].target_first;
        Ok((first, last, first - offset))
    }

    /// Exact relative filenames; caller index ordering has no meaning.
    pub fn validate_files(&self, info_hash: &str, files: &[(&str, bool)]) -> Result<(), String> {
        self.validate_files_with_selection(info_hash, files, false)
    }

    pub(crate) fn validate_files_with_selection(
        &self,
        info_hash: &str,
        files: &[(&str, bool)],
        exact_selection: bool,
    ) -> Result<(), String> {
        self.validate()?;
        if normalized_hash(info_hash)? != self.info_hash {
            return Err(fail("downloaded source hash differs from the saved proof"));
        }
        let expected: HashSet<_> = self
            .selected_files
            .iter()
            .map(|file| file.name.as_str())
            .collect();
        let mut seen = HashSet::new();
        let mut actual = HashSet::new();
        let strict_selection = exact_selection
            || matches!(
                self.origin()?,
                ProofOrigin::AutomaticEntryPack
                    | ProofOrigin::AutomaticNamedPack
                    | ProofOrigin::AutomaticProloguePack
            );
        for &(name, wanted) in files {
            if !seen.insert(name) {
                return Err(fail("duplicate downloaded source filename"));
            }
            if wanted && (post_processing::is_video_file(name) || strict_selection) {
                if !expected.contains(name) {
                    return Err(fail("wanted file has no saved source assignment"));
                }
                self.resolve_file(name)?;
                actual.insert(name);
            }
        }
        if actual != expected {
            return Err(fail(
                "downloaded files do not contain the exact saved selection",
            ));
        }
        let published: HashSet<_> = self.published_files.iter().map(String::as_str).collect();
        if seen != published {
            return Err(fail(
                "downloaded file manifest differs from the saved publication",
            ));
        }
        Ok(())
    }

    pub fn selected_indices(&self, filenames: &[String]) -> Result<Vec<usize>, String> {
        self.validate()?;
        let selected: HashSet<_> = self
            .selected_files
            .iter()
            .map(|file| file.name.as_str())
            .collect();
        let mut seen = HashSet::new();
        let mut indices = Vec::new();
        for (index, name) in filenames.iter().enumerate() {
            if !seen.insert(name.as_str()) {
                return Err(fail("duplicate download filename"));
            }
            if selected.contains(name.as_str()) {
                indices.push(index);
            }
        }
        let published: HashSet<_> = self.published_files.iter().map(String::as_str).collect();
        if indices.len() != selected.len() || seen != published {
            return Err(fail("download file manifest changed before selection"));
        }
        Ok(indices)
    }

    /// A parsing aid for import preflight, never a filesystem or client path.
    /// The caller has already checked the complete manifest and priorities.
    pub(crate) fn bracketed_import_path(&self, filename: &str) -> Option<String> {
        if !self.selected_files.iter().any(|file| file.name == filename) {
            return None;
        }
        FileParsing::for_proof(self.provenance.as_ref()).bracket_path(filename, &self.domain)
    }

    pub fn resolve_file(&self, filename: &str) -> Result<MappedFile, String> {
        let selected = self
            .selected_files
            .iter()
            .find(|file| file.name == filename)
            .ok_or_else(|| fail("file has no saved source assignment"))?;
        let numbered = self.bracketed_import_path(filename);
        let parsed = numbered.as_deref().unwrap_or(filename);
        let basename = Path::new(parsed)
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| fail("invalid source filename"))?;
        let (span, season) =
            crate::services::release_numbering::validated_source_file_span(basename)?;
        if (span.first, span.last, season)
            != (
                selected.source_first,
                selected.source_last,
                selected.source_season,
            )
        {
            return Err(fail("source filename numbering changed"));
        }
        let mapped = episode_mapping::resolve_file(&self.domain.rules, span.first, span.last)
            .map_err(|error| error.to_string())?;
        if (mapped.entry, mapped.first, mapped.last)
            != (
                self.target_anilist_id,
                selected.target_first,
                selected.target_last,
            )
        {
            return Err(fail("saved source destination changed"));
        }
        Ok(mapped)
    }
}
