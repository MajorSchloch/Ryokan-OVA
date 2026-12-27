//! A complete release explicitly numbered from zero. Never infer the
//! numbering of a single file or a partial range from the wanted episode.
use super::*;
use crate::services::{anibridge::prologue::Plan, nyaa::PublishedFiles, release_numbering};
use regex_lite::Regex;
use std::{collections::BTreeMap, sync::LazyLock};

static PACK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(.+?)\s+(?:[- ]+)?[#♯]?0{1,3}[-~]([0-9]{1,4})(?:\s*\+\s*specials?)?(?:\s+\[complete\])?$"
    ).unwrap()
});
static MAIN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^([0-9]{1,4})(?:\s+\[[a-f0-9]{8}\])?(?:\s+[\[(][0-9]{3,4}p(?:[_ .-][a-z0-9.-]+)*[\])])?\.[a-z0-9]+$"
    ).unwrap()
});
static EXTRA: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:self[- ]introduction|special)(?:\s+|$)").unwrap());

pub(super) fn advertised(name: &str) -> bool {
    PACK.is_match(name.trim())
}

fn heading(raw: &str) -> &str {
    let raw = raw.trim();
    raw.strip_prefix('[')
        .and_then(|v| v.split_once(']'))
        .map_or(raw, |(_, title)| title.trim())
}

pub(super) fn matches_title(name: &str, domain: &SourceDomain) -> bool {
    let Some(caps) = PACK.captures(heading(name)) else {
        return false;
    };
    caps[2].parse::<i32>().ok() == Some(domain.rules[0].source_last)
        && domain
            .root_aliases
            .iter()
            .any(|a| a.eq_ignore_ascii_case(caps[1].trim()))
}

// Resolve the full publication again when validating a narrowed receipt.
// Extras must be explicitly labelled, even if they have episode-like numbers.
pub(super) fn complete_selection(preview: &ReviewPreview) -> Result<Vec<String>, String> {
    let d = &preview.domain;
    let [owner] = d.entries.as_slice() else {
        return Err(fail("ambiguous prologue pack owner"));
    };
    let count = owner.episodes.unwrap_or_default();
    if owner.anilist_id != preview.target_anilist_id
        || d.root_anilist_id != owner.anilist_id
        || count < 3
        || d.source_season != 1
        || d.rules
            != [MappingRule {
                source_first: 0,
                source_last: count - 1,
                target_entry: owner.anilist_id,
                target_first: 1,
            }]
        || !owner
            .provider_episodes
            .as_ref()
            .is_some_and(|eps| eps.iter().copied().eq(1..=count))
    {
        return Err(fail("invalid prologue pack domain"));
    }
    let mut names = Vec::new();
    let mut seen = BTreeSet::new();
    for row in &preview.files {
        if !post_processing::is_video_file(&row.name) {
            continue;
        }
        let (folder, base) = row
            .name
            .rsplit_once('/')
            .map_or((None, row.name.as_str()), |(f, b)| (Some(f), b));
        if folder.is_some_and(|f| f.contains('/') || !matches_title(f, d)) {
            return Err(fail("ambiguous prologue pack folder"));
        }
        let (title, part) = heading(base)
            .split_once(" - ")
            .ok_or_else(|| fail("unidentified prologue pack video"))?;
        if !d.root_aliases.iter().any(|a| a.eq_ignore_ascii_case(title)) {
            return Err(fail("different release in prologue pack"));
        }
        if EXTRA.is_match(part) {
            continue;
        }
        let (span, season) = release_numbering::validated_source_file_span(base)?;
        let number = MAIN
            .captures(part)
            .and_then(|caps| caps[1].parse::<i32>().ok());
        if !row.eligible
            || span.special
            || season.is_some()
            || number != Some(span.first)
            || span.first != span.last
            || !seen.insert(span.first)
        {
            return Err(fail(
                "prologue pack contains a duplicate or ambiguous episode",
            ));
        }
        validate_source_file_identity(d, &row.name, span, season, SourceTitleCheck::ResolveUnique)?;
        names.push(row.name.clone());
    }
    if !seen.into_iter().eq(0..count) {
        return Err(fail("incomplete prologue pack"));
    }
    Ok(names)
}

pub(super) async fn prove(
    db: &SqlitePool,
    catalogue: &BTreeMap<i64, AnimeDetail>,
    id: i64,
    plan: &Plan,
    hash: &str,
    url: &str,
    publication: &PublishedFiles,
) -> Result<BoundSourceProof, String> {
    let row = series::get_by_anilist_id(db, id)
        .await
        .map_err(|e| fail(&e.to_string()))?
        .ok_or_else(|| fail("prologue pack needs a tracked entry"))?;
    if row.cumulative_prior_episodes != 0
        || row.mal_id != Some(plan.primary_mal)
        || row.episodes != Some(plan.count)
    {
        return Err(fail("conflicting prologue numbering for the tracked entry"));
    }
    // A held MAL title merge can leave the episode cache stale indefinitely.
    // Ask AniList for this exact entry, without refreshing the held snapshot
    // or importing any segment numbers from MAL.
    let cached = matching_snapshot(db, id, Some(row.id)).await?;
    let detail = if cached.is_stale {
        if metadata_cache::get_mapping_hold(db, row.id, id)
            .await
            .map_err(|e| fail(&e.to_string()))?
            .is_none()
        {
            return Err(fail("prologue identity is stale"));
        }
        crate::services::anilist::get_anime_detail(id)
            .await
            .map_err(|_| fail("fresh prologue identity unavailable"))?
    } else {
        cached.detail
    };
    if detail.id != id
        || detail.id_mal != Some(plan.primary_mal)
        || detail.episodes != Some(plan.count)
        || detail.status != "FINISHED"
        || !(media::is_tv_format(&detail.format) || detail.format == "ONA")
        || auto_search::infer_season_from_detail(&detail) > 1
    {
        return Err(fail(
            "provider ranges disagree with the canonical prologue entry",
        ));
    }
    let aliases = auto_search::collect_aliases(&detail);
    let normalized = aliases
        .iter()
        .map(|a| auto_search::normalize_title(a))
        .collect::<HashSet<_>>();
    if catalogue.iter().any(|(other, m)| {
        *other != id
            && auto_search::collect_aliases(m)
                .iter()
                .any(|a| normalized.contains(&auto_search::normalize_title(a)))
    }) {
        return Err(fail("another release also names this prologue pack"));
    }
    let mut domain = SourceDomain {
        version: 1,
        root_anilist_id: id,
        root_title: display_title(&detail),
        root_aliases: aliases,
        source_season: 1,
        rules: vec![MappingRule {
            source_first: 0,
            source_last: plan.count - 1,
            target_entry: id,
            target_first: 1,
        }],
        entries: vec![DomainEntry {
            anilist_id: id,
            title: display_title(&detail),
            format: detail.format.clone(),
            episodes: Some(plan.count),
            provider_episodes: Some((1..=plan.count).collect()),
        }],
        rules_fingerprint: String::new(),
    };
    if !matches_title(&publication.title, &domain) {
        return Err(fail("prologue publication does not identify this entry"));
    }
    domain.rules_fingerprint = domain.content_fingerprint()?;
    let preview = prepare_review(domain, hash, &publication.files, id)?;
    let names = complete_selection(&preview)?;
    let mut proof = preview.confirm(&names)?;
    proof.version = 2;
    proof.provenance = Some(ProofProvenance::AutomaticProloguePack {
        evidence: AutomaticEvidence {
            verifier_version: 1,
            scope_fingerprint: fingerprint(&(plan, &publication.title))?,
            publication_url: url.to_owned(),
        },
    });
    proof.validate()?;
    Ok(proof)
}
