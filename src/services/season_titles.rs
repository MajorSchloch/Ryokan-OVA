//! Detect a longer, independently named installment before the episode number.
//! A query synonym, a shared root or the text after E05 cannot establish ownership.
use super::{regular_episode_format, source_identity_name};
use crate::models::local_metadata::same_relation_entry;
use sqlx::SqlitePool;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Default, Clone)]
pub(crate) struct SeasonTitles {
    own: HashSet<String>,
    check_cut: bool,
    // Only a unique tracked member of the same franchise can prove a repair.
    // Other catalog names can veto a candidate but cannot authorize a swap.
    competing: HashMap<String, Option<i64>>,
}

#[derive(sqlx::FromRow)]
struct Title {
    id: i64,
    mal: Option<i64>,
    tracked_peer: bool,
    title: String,
    romaji: String,
    english: String,
    native: String,
}

impl Title {
    fn names(&self) -> [&str; 4] {
        [&self.title, &self.romaji, &self.english, &self.native]
    }
}

// Re-edits may combine several broadcast episodes into a single local number.
// A cut label is a veto, never positive evidence for a different episode.
fn cut_label() -> &'static regex_lite::Regex {
    static CUT: std::sync::LazyLock<regex_lite::Regex> = std::sync::LazyLock::new(|| {
        regex_lite::Regex::new(r"(?i)(^|[^a-z0-9])director[.’' _-]*s?[. _-]+cut($|[^a-z0-9])")
            .unwrap()
    });
    &CUT
}

pub(crate) fn directors_cut(title: &str) -> bool {
    cut_label().is_match(title)
}

impl SeasonTitles {
    pub(crate) async fn load(db: &SqlitePool, owner: i64) -> Result<Self, String> {
        // Direct edges often end at the second season. Include releases known
        // through a different member without using their names as search aliases.
        let rows: Vec<Title> = sqlx::query_as(
            "WITH family(id) AS (
                SELECT ?1 UNION SELECT provider_id FROM library_franchise_members
                WHERE folder=(SELECT folder FROM library_franchise_members WHERE provider_id=?1)
             )
             SELECT anilist_id id,mal_id mal,anilist_id IN family tracked_peer,title,
                    title_romaji romaji,title_english english,title_native native FROM series
             UNION ALL
             SELECT related_provider_id,related_mal_id,0,'',title_romaji,title_english,title_native
               FROM series_relations_cache WHERE media_type='ANIME' AND series_id IN
                    (SELECT id FROM series WHERE anilist_id IN family)
             UNION ALL
             SELECT related_provider_id,related_mal_id,0,'',title_romaji,title_english,title_native
               FROM provider_relations_cache WHERE media_type='ANIME' AND provider_id IN family",
        )
        .bind(owner)
        .fetch_all(db)
        .await
        .map_err(|e| format!("Episode mapping: cannot check season titles: {e}"))?;
        let Some(target) = rows.iter().find(|row| row.id == owner && row.tracked_peer) else {
            return Ok(Self::default());
        };
        let names = |r: &Title| {
            r.names()
                .into_iter()
                .filter_map(|s| source_identity_name(s, false).ok())
                .collect::<HashSet<_>>()
        };
        let mut result = Self {
            own: names(target),
            check_cut: !target.names().into_iter().any(directors_cut),
            ..Self::default()
        };
        // An explicit season can supply negative context without turning a
        // stripped franchise root into evidence for a same-quality replacement.
        let mut roots = result.own.clone();
        let explicit = |s: &str| super::explicit_season_alias(s).map(|(_, base)| base);
        roots.extend(target.names().into_iter().filter_map(explicit));
        let mut seen = HashMap::new();
        for r in &rows {
            // Do the inexpensive prefix check before strict structural parsing.
            if !r.names().into_iter().any(|name| {
                let key = crate::services::auto_search::normalize_title(name);
                roots.iter().any(|base| key.starts_with(base))
            }) {
                continue;
            }
            if same_relation_entry((owner, target.mal), (r.id, r.mal)) {
                continue;
            }
            let canonical = names(r);
            let extra = r.names().into_iter().filter_map(explicit);
            for name in canonical.iter().cloned().chain(extra) {
                if result.own.contains(&name)
                    || !roots.iter().any(|base| {
                        name.strip_prefix(base).is_some_and(|tail| {
                            tail.starts_with(' ') && tail.chars().any(char::is_alphabetic)
                        })
                    })
                {
                    continue;
                }
                let id = seen.entry(name.clone()).or_insert(r.id);
                if *id != r.id {
                    *id = 0;
                }
                let exact = canonical.contains(&name);
                let peer = result.competing.entry(name).or_default();
                if *id == 0 {
                    *peer = None;
                } else if exact && r.tracked_peer && r.id > 0 {
                    *peer = Some(r.id);
                }
            }
        }
        Ok(result)
    }

    pub(crate) async fn for_detail(
        db: &SqlitePool,
        detail: &crate::services::anilist::AnimeDetail,
    ) -> Result<Self, String> {
        if regular_episode_format(&detail.format, detail.episodes) {
            Self::load(db, detail.id).await
        } else {
            Ok(Self::default())
        }
    }

    pub(crate) fn conflict(&self, name: &str) -> Option<String> {
        if self.competing.is_empty() {
            return None;
        }
        let heading = source_identity_name(name, true).ok()?;
        self.conflicts_heading(&heading).then_some(heading)
    }

    pub(crate) fn conflicts_heading(&self, heading: &str) -> bool {
        if self.own.contains(heading) {
            return false;
        }
        // Extra pre-episode words may be a further installment or metadata.
        // Return the entire heading so only exact names can prove a repair.
        self.competing.keys().any(|name| {
            heading == name
                || heading
                    .strip_prefix(name)
                    .is_some_and(|s| s.starts_with(' '))
        })
    }

    pub(crate) fn conflicts_cut(&self, edited: bool) -> bool {
        self.check_cut && edited
    }

    pub(crate) fn check(&self, name: &str) -> Result<(), String> {
        if self.conflicts_cut(directors_cut(name)) {
            return Err("Episode mapping: this Director’s Cut may combine or renumber episodes. Check the edition before importing.".into());
        }
        if let Some(other) = self.conflict(name) {
            return Err(format!(
                "Episode mapping: the source names another release ({other}). Review its season before importing."
            ));
        }
        Ok(())
    }

    pub(crate) fn check_result(
        &self,
        result: &crate::services::nyaa::SearchResult,
    ) -> Result<(), String> {
        if let Some(proof) = result
            .release_mapping
            .as_ref()
            .and_then(|m| m.bound_source())
        {
            // A numbering proof does not establish which edit was selected.
            if self.conflicts_cut(
                directors_cut(&result.title)
                    || proof.selected_files.iter().any(|f| directors_cut(&f.name)),
            ) {
                return Err(
                    "Episode mapping: check the Director’s Cut edition before importing.".into(),
                );
            }
            return Ok(());
        }
        if result.is_batch && !self.conflicts_cut(directors_cut(&result.title)) {
            return Ok(());
        }
        self.check(&result.title)
    }

    // Removing the edition marker is only for cross-checking a recorded
    // conflict. Never use the shortened name to admit a new acquisition.
    pub(crate) fn edition_episode(&self, name: &str, episode: i32, season: i32, cut: bool) -> bool {
        if !self.check_cut || directors_cut(name) != cut {
            return false;
        }
        let cleaned = cut_label().replace(name, "$1 $2");
        !super::conflicting_numbered_special(name)
            && source_identity_name(&cleaned, true).is_ok_and(|heading| self.own.contains(&heading))
            && super::validated_source_file_span(&cleaned).is_ok_and(|(span, number)| {
                !span.special
                    && span.first == episode
                    && span.last == episode
                    && (number == Some(season) || (!cut && season == 1 && number.is_none()))
            })
    }

    // A replacement without a separate file mapping must independently
    // identify exactly the same local episode in both names.
    pub(crate) fn owns_episode(&self, name: &str, episode: i32) -> bool {
        !self.conflicts_cut(directors_cut(name))
            && source_identity_name(name, true).is_ok_and(|heading| self.own.contains(&heading))
            && super::validated_source_file_span(name)
                .is_ok_and(|(span, _)| span.first == episode && span.last == episode)
    }

    pub(crate) fn unique_peer(&self, heading: &str) -> bool {
        self.competing.get(heading).is_some_and(Option::is_some)
    }

    pub(crate) fn episode_title_collision(&self, heading: &str, title: &str) -> bool {
        let title = crate::services::auto_search::normalize_title(title);
        self.own.iter().any(|base| {
            heading
                .strip_prefix(base)
                .is_some_and(|rest| rest.trim() == title)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn alternate_edits_need_their_own_numbering() {
        let mut titles = SeasonTitles {
            check_cut: true,
            ..Default::default()
        };
        for s in [
            "The Journey (Director's Cut) S01E01",
            "The Journey - Director s Cut S01E02",
            "The.Journey.Directors.Cut.E03",
            "The Journey [Director’s Cut] - 04",
        ] {
            assert!(titles.check(s).is_err(), "{s}");
        }
        assert!(titles.check("Journey - Director's Chair - 03").is_ok());
        titles.check_cut = false;
        assert!(titles.check("Journey - Director's Cut - 03").is_ok());
    }

    #[test]
    fn edition_sources_require_the_same_single_slot_and_season_in_each_name() {
        let titles = SeasonTitles {
            own: HashSet::from(["the journey".to_owned()]),
            check_cut: true,
            ..Default::default()
        };
        for cut in [
            "[Group] The Journey - Director's Cut S01E03.mkv",
            "The.Journey.S01E03.DIRECTORS.CUT.German.Subbed.1080p.mkv",
            "[Group] The Journey (Director’s Cut) S01E03.mkv [00000228]",
        ] {
            assert!(titles.edition_episode(cut, 3, 1, true), "{cut}");
            assert!(!titles.edition_episode(cut, 3, 1, false));
            assert!(!titles.edition_episode(cut, 3, 2, true));
        }
        assert!(titles.edition_episode("The Journey - 03 [1080p]", 3, 1, false));
        for other in [
            "The Journey S02E03",
            "The Journey S01E03-04",
            "The Journey S01E03 Special 3",
            "The Journey S01E04",
            "The Journey Aftermath S01E03",
        ] {
            assert!(!titles.edition_episode(other, 3, 1, false), "{other}");
        }
    }

    #[test]
    fn only_a_specific_heading_can_prove_a_wrong_season() {
        let titles = SeasonTitles {
            own: HashSet::from(["a long journey".into()]),
            check_cut: true,
            competing: HashMap::from([
                ("a long journey aftermath".into(), Some(42)),
                ("a long journey return".into(), None),
            ]),
        };
        assert!(titles.owns_episode("A Long Journey - 03 [1080p]", 3));
        assert!(!titles.owns_episode("A Long Journey - 04 [1080p]", 3));
        assert!(!titles.owns_episode("A Long Journey - 03-04 [1080p]", 3));
        assert!(!titles.owns_episode("A Long Journey - Aftermath - 03 [1080p]", 3));
        for s in [
            "[Group] A Long Journey - Aftermath - 03 [1080p].mkv",
            "A.Long.Journey.Aftermath.S01E03.1080p",
            "A Long Journey [Aftermath] - 03",
        ] {
            let name = titles.conflict(s).unwrap();
            assert!(titles.unique_peer(&name), "{s}");
            assert!(titles.episode_title_collision(&name, "Aftermath"));
        }
        for s in [
            "A Long Journey - Aftermath - Pilot - 03",
            "A Long Journey - Aftermath (Multi-Subs) - 03",
            "A Long Journey - Return - 03",
        ] {
            let heading = titles.conflict(s).unwrap();
            assert!(!titles.unique_peer(&heading), "{s}");
        }
        for s in [
            "A Long Journey - 03 - Aftermath",
            "A Long Journey - Pilot - 03",
            "A Long Journey - Aftermaths - 03",
            "A Long Journey - 03",
        ] {
            assert!(titles.check(s).is_ok(), "{s}");
        }
    }
}
