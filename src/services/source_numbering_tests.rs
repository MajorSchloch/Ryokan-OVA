use super::*;

#[test]
fn entry_pack_proof_requires_complete_unique_episode_files_and_one_wanted_priority() {
    let owner = 9000001;
    let title = "Quiet Horizon";
    let domain = domain(owner, title, 3, vec![entry(owner, title, 3)]);
    let hash = "bbc19f4ddcce0fdd8f33c9da7953bca301a83f8c";
    let url = "https://nyaa.si/view/1428088";
    let files = vec![
        "Quiet Horizon/Quiet Horizon - 01.mkv".to_string(),
        "Quiet Horizon/Quiet Horizon - 02.mkv".to_string(),
        "Quiet Horizon/Quiet Horizon - 03.mkv".to_string(),
        "Quiet Horizon/cover.png".to_string(),
    ];
    let proof = BoundSourceProof::for_entry_pack(domain.clone(), hash, &files, url, 2).unwrap();
    assert_eq!(proof.origin().unwrap(), ProofOrigin::AutomaticEntryPack);
    assert_eq!(proof.episodes(), [2]);
    assert_eq!(proof.selected_indices(&files).unwrap(), [1]);
    let mut wanted = vec![
        (files[0].as_str(), false),
        (files[1].as_str(), true),
        (files[2].as_str(), false),
        (files[3].as_str(), false),
    ];
    proof.validate_files(hash, &wanted).unwrap();
    wanted[3].1 = true;
    assert!(proof.validate_files(hash, &wanted).is_err());
    wanted[3].1 = false;
    wanted[2].0 = "Quiet Horizon/Quiet Horizon - 03v2.mkv";
    assert!(proof.validate_files(hash, &wanted).is_err());

    let mut ambiguous = files.clone();
    ambiguous.push("Quiet Horizon/Quiet Horizon - 02v2.mkv".to_string());
    let mut wrong_season = files.clone();
    wrong_season[2] = "Quiet Horizon/Quiet Horizon S02E03.mkv".to_string();
    let mut missing = files;
    missing.remove(2);
    for invalid in [ambiguous, wrong_season, missing] {
        assert!(BoundSourceProof::for_entry_pack(domain.clone(), hash, &invalid, url, 2).is_err());
    }
}

#[test]
fn native_range_binds_only_one_file_and_requires_every_advertised_slot() {
    let owner = 9000001;
    let title = "Quiet Horizon";
    let domain = domain(owner, title, 12, vec![entry(owner, title, 12)]);
    let hash = "bbc19f4ddcce0fdd8f33c9da7953bca301a83f8c";
    let mut files: Vec<_> = (3..=11)
        .map(|n| format!("{title} E03-E11 WEB-DL 1080p/{title} E{n:02} WEB-DL 1080p.mkv"))
        .collect();
    let bind = |files: &[String], episode| {
        BoundSourceProof::for_native_range(domain.clone(), hash, files, episode, (3, 11))
    };
    let proof = bind(&files, 7).unwrap();
    assert_eq!(proof.episodes(), [7]);
    assert_eq!(proof.selected_indices(&files).unwrap(), [4]);
    assert!(bind(&files, 2).is_err());
    assert!(bind(&files, 12).is_err());
    let mut manifest: Vec<_> = files
        .iter()
        .enumerate()
        .map(|(i, f)| (f.as_str(), i == 4))
        .collect();
    proof.validate_files(hash, &manifest).unwrap();
    manifest[1].1 = true;
    assert!(proof.validate_files(hash, &manifest).is_err());
    manifest[1] = ("Quiet Horizon - 04v2.mkv", false);
    assert!(proof.validate_files(hash, &manifest).is_err());
    assert!(bind(&files[1..], 7).is_err());
    for name in [
        "Other Show - 05.mkv",
        "Quiet Horizon - 04.mkv",
        "Quiet Horizon S02E05.mkv",
        "Quiet Horizon E01-E05.mkv",
    ] {
        let mut invalid = files.clone();
        invalid[2] = name.into();
        assert!(bind(&invalid, 7).is_err(), "{name}");
    }
    files.push("Quiet Horizon - 12.mkv".into());
    assert!(bind(&files, 7).is_err());
}

#[test]
fn native_range_binds_terminal_bracket_numbers_only_in_a_complete_named_manifest() {
    let owner = 9000001;
    let title = "Quiet Horizon";
    let domain = domain(owner, title, 12, vec![entry(owner, title, 12)]);
    let hash = "bbc19f4ddcce0fdd8f33c9da7953bca301a83f8c";
    let folder = "[Group] Quiet Horizon [WEB-DL 1080p]";
    let files: Vec<_> = (1..=11)
        .map(|n| format!("{folder}/Quiet_Horizon_[{n:02}].mkv"))
        .collect();
    let bind = |files: &[String]| {
        BoundSourceProof::for_native_range(domain.clone(), hash, files, 11, (1, 11))
    };
    let proof = bind(&files).unwrap();
    assert_eq!(proof.selected_indices(&files).unwrap(), [10]);
    assert_eq!(proof.resolve_file(&files[10]).unwrap().first, 11);
    assert!(proof.resolve_file(&files[0]).is_err());
    assert!(proof.bracketed_import_path(&files[0]).is_none());
    let mut renamed = files.clone();
    renamed[10] = format!("{folder}/Quiet Horizon - 11.mkv");
    assert!(proof.selected_indices(&renamed).is_err());
    let mut full = files.clone();
    full.push(format!("{folder}/Quiet_Horizon_[12].mkv"));
    assert!(
        BoundSourceProof::for_entry_pack(
            domain.clone(),
            hash,
            &full,
            "https://nyaa.si/view/1428088",
            11
        )
        .is_err()
    );
    assert!(bind(&files[1..]).is_err());
    for bad in [
        "Quiet_Horizon_[06].mkv",
        "Quiet_Horizon_[05]_[01].mkv",
        "Quiet_Horizon_S02E05_[05].mkv",
        "Quiet_Horizon_[OVA]_[05].mkv",
        "Quiet_Horizon_[00000005].mkv",
        "Quiet_Horizon_[05]_v2.mkv",
        "Quiet Horizon - 05 [09].mkv",
        "Quiet Horizon - 05.mkv",
        "Other_Title_[05].mkv",
        "[05].mkv",
    ] {
        let mut invalid = files.clone();
        invalid[4] = format!("{folder}/{bad}");
        assert!(bind(&invalid).is_err(), "{bad}");
    }
}

fn entry(id: i64, title: &str, count: i32) -> DomainEntry {
    DomainEntry {
        anilist_id: id,
        title: title.into(),
        format: "TV".into(),
        episodes: Some(count),
        provider_episodes: Some((1..=count).collect()),
    }
}

pub(crate) fn domain(
    root: i64,
    title: &str,
    count: i32,
    entries: Vec<DomainEntry>,
) -> SourceDomain {
    let mut rules = anime_relations::finite_source_rules(root).unwrap();
    rules.push(MappingRule {
        source_first: 1,
        source_last: count,
        target_entry: root,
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
    let mut domain = SourceDomain {
        version: 1,
        root_anilist_id: root,
        root_title: title.into(),
        root_aliases: vec![title.into()],
        source_season: 1,
        rules,
        entries,
        rules_fingerprint: String::new(),
    };
    domain.rules_fingerprint = domain.content_fingerprint().unwrap();
    domain.validate().unwrap();
    domain
}

fn stone_domain() -> SourceDomain {
    domain(
        172019,
        "Dr. Stone: Science Future",
        12,
        vec![
            entry(172019, "Dr. Stone: Science Future", 12),
            entry(189117, "Dr. Stone: Science Future Part 2", 12),
            entry(199221, "Dr. Stone: Science Future Part 3", 13),
        ],
    )
}

pub(crate) fn lagoon_domain() -> SourceDomain {
    domain(
        889,
        "Black Lagoon",
        12,
        vec![
            entry(889, "Black Lagoon", 12),
            entry(1519, "Black Lagoon: The Second Barrage", 12),
        ],
    )
}

fn stone_files() -> Vec<String> {
    (1..=38)
        .map(|episode| format!("[Erai-raws] Dr. Stone: Science Future - {episode:02} [1080p].mkv"))
        .collect()
}

pub(crate) fn lagoon_files() -> Vec<String> {
    (1..=29)
        .map(|episode| {
            format!(
                "[Legion] Black Lagoon - {episode:02} [BD x264 1080p 10bit FLAC][Dual Audio].mkv"
            )
        })
        .collect()
}

pub(crate) fn lagoon_proof() -> BoundSourceProof {
    let files = lagoon_files();
    let preview = prepare_review(
        lagoon_domain(),
        "91a564c6d0f605344b67cef81eeab3199d61872b",
        &files,
        1519,
    )
    .unwrap();
    preview.confirm(&files[12..24]).unwrap()
}

#[test]
fn finite_domains_project_source_roots_without_graph_offsets_or_wanted_slots() {
    let files = stone_files();
    for (raw, target, own) in [
        (12, 172019, 12),
        (13, 189117, 1),
        (24, 189117, 12),
        (25, 199221, 1),
        (37, 199221, 13),
    ] {
        let preview = prepare_review(
            stone_domain(),
            "e4d62dcf1963a4a7022840c8e935c54fbd0cbcc3",
            &files,
            target,
        )
        .unwrap();
        let proof = preview.confirm(&[files[raw - 1].clone()]).unwrap();
        assert_eq!(proof.episodes(), [own]);
        assert_eq!(proof.resolve_file(&files[raw - 1]).unwrap().entry, target);
        assert_eq!(proof.resolve_file(&files[raw - 1]).unwrap().first, own);
    }
    let preview = prepare_review(stone_domain(), &"a".repeat(40), &files, 172019).unwrap();
    assert!(
        preview.confirm(&[files[12].clone()]).is_err(),
        "source13 belongs to Part2, never the requested first cour"
    );
    assert!(
        preview.confirm(&[files[37].clone()]).is_err(),
        "source38 is outside the finite source domain"
    );
    let new_world = vec!["[Erai-raws] Dr. Stone: New World - 34 [1080p].mkv".into()];
    let preview = prepare_review(stone_domain(), &"b".repeat(40), &new_world, 172019).unwrap();
    assert!(
        preview.confirm(&new_world).is_err(),
        "a graph-derived22 cannot create a NewWorld34 mapping"
    );
}

#[test]
fn reviewed_lagoon_selection_preserves_gaps_and_provider_namespaces() {
    let proof = lagoon_proof();
    assert_eq!(proof.episodes(), (1..=12).collect::<Vec<_>>());
    assert_eq!(proof.source_span().unwrap(), (13, 24, 1));
    let files = lagoon_files();
    let selected = vec![files[12].clone(), files[14].clone()];
    let narrowed = proof.narrow_to(&selected).unwrap();
    assert_eq!(narrowed.episodes(), [1, 3]);
    assert!(narrowed.is_within_review(&proof));
    assert!(!proof.is_within_review(&narrowed));
    assert!(narrowed.resolve_file(&files[13]).is_err());
    assert_eq!(
        narrowed.resolve_file(&files[14]).unwrap().first,
        3,
        "source15 is translated before validating canonical provider episode3"
    );
    assert!(proof.narrow_to(&[files[11].clone()]).is_err());
    assert!(proof.narrow_to(&[files[24].clone()]).is_err());
    assert!(proof.narrow_to(&[]).is_err());
    let mut partial = lagoon_domain();
    partial
        .entries
        .iter_mut()
        .find(|entry| entry.anilist_id == 1519)
        .unwrap()
        .provider_episodes = Some(vec![1, 2]);
    partial.rules_fingerprint = partial.content_fingerprint().unwrap();
    let preview = prepare_review(partial, &proof.info_hash, &files, 1519).unwrap();
    assert!(
        preview.confirm(&[files[14].clone()]).is_err(),
        "a provider gap cannot become an identity fallback"
    );
}

#[test]
fn exact_hash_and_full_relative_manifest_are_required_after_restart() {
    let proof = lagoon_proof();
    let restored: BoundSourceProof =
        serde_json::from_str(&serde_json::to_string(&proof).unwrap()).unwrap();
    restored.validate().unwrap();
    let mut files = lagoon_files();
    files.reverse();
    let selected = restored.selected_indices(&files).unwrap();
    assert_eq!(selected.len(), 12);
    let wanted: Vec<_> = files
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), selected.contains(&index)))
        .collect();
    restored
        .validate_files(&restored.info_hash, &wanted)
        .unwrap();
    assert!(restored.validate_files(&"f".repeat(40), &wanted).is_err());
    let mut changed = files.clone();
    changed[0] = format!("renamed/{}", changed[0]);
    assert!(
        restored.selected_indices(&changed).is_err(),
        "unwanted files are still part of the exact source manifest"
    );
    let all_wanted: Vec<_> = files.iter().map(|name| (name.as_str(), true)).collect();
    assert!(
        restored
            .validate_files(&restored.info_hash, &all_wanted)
            .is_err()
    );
    let mut tampered = restored.clone();
    tampered.selected_files[0].target_first = 2;
    assert!(tampered.validate().is_err());
    let mut wrong_root = restored.clone();
    wrong_root.domain.root_anilist_id = 172019;
    assert!(wrong_root.validate().is_err());
}

#[test]
fn file_ownership_conflicts_and_cross_entry_spans_cannot_be_reviewed_away() {
    for name in [
        "[G] Black Lagoon: Roberta's Blood Trail - 15 [1080p].mkv",
        "[G] Black Lagoon Part 2 - 15 [1080p].mkv",
        "[G] Black Lagoon - 12-13 [1080p].mkv",
        "[G] Foreign Story - 15 [1080p].mkv",
        "[G] Black Lagoon - 15 - Episode Title S02E16.mkv",
        "[G] Black Lagoon S02E15 [1080p].mkv",
        "[G] Black Lagoon Season 2 - 15 [1080p].mkv",
        "Season 2/[G] Black Lagoon - 15 [1080p].mkv",
        "Part 2/[G] Black Lagoon - 15 [1080p].mkv",
    ] {
        let names = vec![name.into()];
        let preview = prepare_review(lagoon_domain(), &"c".repeat(40), &names, 1519).unwrap();
        assert!(preview.confirm(&names).is_err(), "{name}");
    }
    let mut conflict = lagoon_domain();
    conflict.rules.push(MappingRule {
        source_first: 15,
        source_last: 15,
        target_entry: 889,
        target_first: 1,
    });
    conflict.rules_fingerprint = conflict.content_fingerprint().unwrap();
    assert!(conflict.validate().is_err());
    let mut open = lagoon_domain();
    open.rules[0].source_last = MAX_PLAUSIBLE_EPISODES + 1;
    open.rules_fingerprint = open.content_fingerprint().unwrap();
    assert!(open.validate().is_err());
}

#[test]
fn v2_mapping_keeps_exact_coverage_and_legacy_serialization_unchanged() {
    use crate::services::release_numbering::ReleaseMapping;
    let files = lagoon_files();
    let proof = lagoon_proof().narrow_to(&[files[14].clone()]).unwrap();
    let mapping = ReleaseMapping::from_bound_source(&proof).unwrap();
    assert_eq!(mapping.episodes(), [3]);
    assert_eq!(mapping.offset(), 12);
    assert!(!mapping.contains_episode(2));
    assert_eq!(mapping.resolve_bound_file(&files[14]).unwrap().first, 3);
    let json = serde_json::to_string(&mapping).unwrap();
    let restored: ReleaseMapping = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, mapping);
    let legacy = r#"{"version":1,"anilist_id":1519,"tv_series":true,"source_first":3,"source_last":3,"target_first":3,"source_season":2,"basis":"season_relative"}"#;
    let old: ReleaseMapping = serde_json::from_str(legacy).unwrap();
    old.validate().unwrap();
    assert_eq!(serde_json::to_string(&old).unwrap(), legacy);
    let mut forged: serde_json::Value = serde_json::from_str(&json).unwrap();
    forged["version"] = 1.into();
    assert!(
        serde_json::from_value::<ReleaseMapping>(forged)
            .unwrap()
            .validate()
            .is_err()
    );
}

#[test]
fn prologue_receipt_requires_complete_unique_files_even_for_one_slot() {
    let owner = 9000001;
    let title = "Quiet Horizon";
    let mut domain = domain(owner, title, 3, vec![entry(owner, title, 3)]);
    domain.rules[0].source_first = 0;
    domain.rules[0].source_last = 2;
    domain.entries[0].format = "ONA".into();
    domain.rules_fingerprint = domain.content_fingerprint().unwrap();
    let folder = "[Fixture] Quiet Horizon #00-02+Specials [complete]";
    assert!(prologue::matches_title(folder, &domain));
    for label in [
        "Quiet Horizon 01-03",
        "Quiet Horizon 00-03",
        "Quiet Horizon S2 00-02",
        "Quiet Horizon 00-02+Movie",
    ] {
        assert!(!prologue::matches_title(label, &domain));
    }
    let hash = "aa".repeat(20);
    let name = |suffix: &str| {
        format!("{folder}/[Fixture] Quiet Horizon - {suffix} [C0FFEE00] (1080p_H264-AAC).mkv")
    };
    let files = ["00", "01", "02", "Special 01", "Self-introduction 01"].map(name);
    let check = |files: &[String]| {
        let preview = prepare_review(domain.clone(), &hash, files, owner)?;
        let names = prologue::complete_selection(&preview)?;
        let mut proof = preview.confirm(&names)?;
        proof.version = 2;
        proof.provenance = Some(ProofProvenance::AutomaticProloguePack {
            evidence: AutomaticEvidence {
                verifier_version: 1,
                scope_fingerprint: "b".repeat(64),
                publication_url: "https://nyaa.si/view/990100".to_string(),
            },
        });
        proof.validate()?;
        Ok::<_, String>(proof)
    };
    let full = check(&files).unwrap();
    assert_eq!(full.episodes(), [1, 2, 3]);
    let first = full.narrow_to(&files[..1]).unwrap();
    assert_eq!(first.episodes(), [1]);
    assert!(first.is_within_review(&full));
    assert!(full.narrow_to(&files[3..4]).is_err());
    let mut changed = files.clone();
    changed[4] = name("Special 02");
    assert!(!first.is_within_review(&check(&changed).unwrap()));
    assert!(first.selected_indices(&changed).is_err());
    for bad in [
        "03",
        "01",
        "02-03",
        "02.5",
        "02 Special",
        "S02E02",
        "Self-introduction 02",
    ] {
        let mut changed = files.clone();
        changed[2] = name(bad);
        assert!(check(&changed).is_err(), "{bad}");
    }
    let mut mixed = files.clone();
    mixed[2] = mixed[2].replace("Quiet Horizon -", "Another Show -");
    assert!(check(&mixed).is_err());
    assert!(check(&files[1..]).is_err());
}
