use std::collections::BTreeMap;

use tempfile::tempdir;
use testsweeper::model::{
    BuildPlatform, CampaignFingerprint, CampaignPhase, CampaignStatus, Outcome,
    SignalElementDescriptor, SignalFamily, TestKey, TestObservation,
};
use testsweeper::store::{
    CampaignSeed, EnvironmentKey, FingerprintInput, MutantOutcome, MutantRecord, RefreshMode,
    Store, compute_fingerprints,
};

#[test]
fn same_fingerprint_resumes_but_changed_fingerprint_creates_campaign() {
    let temp = tempdir().unwrap();
    let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();

    let first = store
        .begin_or_resume(&seed("sha256:first", "semantic-a"), RefreshMode::Reuse)
        .unwrap();
    store
        .save_observation(&first.id, &observation("crate::a", Outcome::Passed, 11))
        .unwrap();

    let resumed = store
        .begin_or_resume(&seed("sha256:first", "semantic-a"), RefreshMode::Reuse)
        .unwrap();

    assert_eq!(resumed.id, first.id);
    assert_eq!(store.completed_keys(&resumed.id).unwrap().len(), 1);

    let changed = store
        .begin_or_resume(&seed("sha256:second", "semantic-b"), RefreshMode::Reuse)
        .unwrap();

    assert_ne!(changed.id, first.id);
}

#[test]
fn complete_campaign_is_reused_until_refresh_forces_a_new_campaign() {
    let temp = tempdir().unwrap();
    let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();

    let first = store
        .begin_or_resume(&seed("sha256:first", "semantic-a"), RefreshMode::Reuse)
        .unwrap();
    store.set_phase(&first.id, CampaignPhase::Render).unwrap();
    store.finish(&first.id, CampaignStatus::Complete).unwrap();

    let reused = store
        .begin_or_resume(&seed("sha256:first", "semantic-a"), RefreshMode::Reuse)
        .unwrap();
    assert_eq!(reused.id, first.id);
    assert_eq!(reused.status, CampaignStatus::Complete);

    let refreshed = store
        .begin_or_resume(&seed("sha256:first", "semantic-a"), RefreshMode::Refresh)
        .unwrap();
    assert_ne!(refreshed.id, first.id);
    assert_eq!(refreshed.status, CampaignStatus::InProgress);
}

#[test]
fn mutant_results_resume_and_score_correctly() {
    let temp = tempdir().unwrap();
    let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();
    let campaign = store
        .begin_or_resume(&seed("sha256:first", "semantic-a"), RefreshMode::Reuse)
        .unwrap();

    let mutant = MutantRecord {
        mutant_id: "src/lib.rs:2:5: replace foo -> bool with true".to_owned(),
        file: "src/lib.rs".to_owned(),
        span: testsweeper::rust::SourceSpan::new(2, 5, 4, 1),
        genre: "FnValue".to_owned(),
        diff: "--- a\n+++ b\n".to_owned(),
    };
    store.save_mutant(&campaign.id, &mutant).unwrap();
    store.save_mutant(&campaign.id, &mutant).unwrap(); // idempotent, must not error or duplicate

    let killer = test_key("crate::a");
    let survivor = test_key("crate::b");
    store
        .save_mutant_result(
            &campaign.id,
            &mutant.mutant_id,
            &killer,
            MutantOutcome::Killed,
        )
        .unwrap();
    store
        .save_mutant_result(
            &campaign.id,
            &mutant.mutant_id,
            &survivor,
            MutantOutcome::Survived,
        )
        .unwrap();

    let completed = store.completed_mutant_results(&campaign.id).unwrap();
    assert_eq!(completed.len(), 2);
    assert!(completed.contains(&(mutant.mutant_id.clone(), killer.clone())));
    assert!(completed.contains(&(mutant.mutant_id.clone(), survivor.clone())));

    let results = store.mutant_results(&campaign.id).unwrap();
    assert_eq!(results.len(), 2);
    assert!(results.contains(&(
        mutant.mutant_id.clone(),
        killer.clone(),
        MutantOutcome::Killed
    )));
    assert!(results.contains(&(
        mutant.mutant_id.clone(),
        survivor.clone(),
        MutantOutcome::Survived
    )));

    // save_mutant_result upserts: re-saving the survivor as killed must
    // overwrite the prior outcome, not add a second row.
    store
        .save_mutant_result(
            &campaign.id,
            &mutant.mutant_id,
            &survivor,
            MutantOutcome::Killed,
        )
        .unwrap();
    let updated_results = store.mutant_results(&campaign.id).unwrap();
    assert_eq!(updated_results.len(), 2);
    assert!(updated_results.contains(&(
        mutant.mutant_id.clone(),
        survivor.clone(),
        MutantOutcome::Killed
    )));
    assert!(!updated_results.contains(&(
        mutant.mutant_id.clone(),
        survivor.clone(),
        MutantOutcome::Survived
    )));

    let stored = store.stored_mutants(&campaign.id).unwrap();
    assert_eq!(stored, vec![mutant]);
}

#[test]
fn clear_mutants_discards_the_campaigns_mutants_and_their_results() {
    let temp = tempdir().unwrap();
    let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();
    let campaign = store
        .begin_or_resume(&seed("sha256:first", "semantic-a"), RefreshMode::Reuse)
        .unwrap();
    let other = store
        .begin_or_resume(&seed("sha256:second", "semantic-b"), RefreshMode::Reuse)
        .unwrap();
    let mutant = MutantRecord {
        mutant_id: "src/lib.rs:2:5: replace foo -> bool with true".to_owned(),
        file: "src/lib.rs".to_owned(),
        span: testsweeper::rust::SourceSpan::new(2, 5, 4, 1),
        genre: "FnValue".to_owned(),
        diff: "--- a\n+++ b\n".to_owned(),
    };
    for id in [&campaign.id, &other.id] {
        store.save_mutant(id, &mutant).unwrap();
        store
            .save_mutant_result(
                id,
                &mutant.mutant_id,
                &test_key("crate::a"),
                MutantOutcome::Killed,
            )
            .unwrap();
    }

    store.clear_mutants(&campaign.id).unwrap();

    assert!(store.stored_mutants(&campaign.id).unwrap().is_empty());
    assert!(
        store.mutant_results(&campaign.id).unwrap().is_empty(),
        "results must be deleted too, not orphaned by a cascade that never fires"
    );
    assert_eq!(store.stored_mutants(&other.id).unwrap(), vec![mutant]);
    assert_eq!(store.mutant_results(&other.id).unwrap().len(), 1);
}

#[test]
fn mutant_writes_make_their_campaign_the_latest() {
    let temp = tempdir().unwrap();
    let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();

    let older = store
        .begin_or_resume(&seed("sha256:older", "semantic-older"), RefreshMode::Reuse)
        .unwrap();
    let newer = store
        .begin_or_resume(&seed("sha256:newer", "semantic-newer"), RefreshMode::Reuse)
        .unwrap();
    assert_eq!(store.latest_campaign_id().unwrap(), Some(newer.id.clone()));

    let mutant = MutantRecord {
        mutant_id: "src/lib.rs:2:5: replace foo -> bool with true".to_owned(),
        file: "src/lib.rs".to_owned(),
        span: testsweeper::rust::SourceSpan::new(2, 5, 4, 1),
        genre: "FnValue".to_owned(),
        diff: "--- a\n+++ b\n".to_owned(),
    };
    store.save_mutant(&older.id, &mutant).unwrap();

    assert_eq!(
        store.latest_campaign_id().unwrap(),
        Some(older.id.clone()),
        "saving a mutant on the older campaign must make it the latest again"
    );

    store
        .save_mutant_result(
            &older.id,
            &mutant.mutant_id,
            &test_key("crate::a"),
            MutantOutcome::Killed,
        )
        .unwrap();

    assert_eq!(
        store.latest_campaign_id().unwrap(),
        Some(older.id),
        "saving a mutant result must also refresh the campaign's recency"
    );
}

#[test]
fn reopen_preserves_atomic_upserts_and_status_transitions() {
    let temp = tempdir().unwrap();
    let path = temp.path().join("cache.sqlite");

    let campaign_id = {
        let mut store = Store::open(&path).unwrap();
        let campaign = store
            .begin_or_resume(&seed("sha256:first", "semantic-a"), RefreshMode::Reuse)
            .unwrap();
        store
            .save_observation(&campaign.id, &observation("crate::a", Outcome::Passed, 11))
            .unwrap();
        store
            .save_observation(&campaign.id, &observation("crate::a", Outcome::Failed, 19))
            .unwrap();
        store
            .set_phase(&campaign.id, CampaignPhase::Observe)
            .unwrap();
        store
            .finish(&campaign.id, CampaignStatus::Incomplete)
            .unwrap();
        campaign.id
    };

    let reopened = Store::open(&path).unwrap();
    let loaded = reopened.load_campaign(&campaign_id).unwrap();

    assert_eq!(loaded.campaign.status, CampaignStatus::Incomplete);
    assert_eq!(loaded.campaign.phase, CampaignPhase::Observe);
    assert_eq!(loaded.campaign.observations.len(), 1);
    assert_eq!(loaded.campaign.observations[0].outcome, Outcome::Failed);
    assert_eq!(loaded.campaign.observations[0].duration_ms, 19);
}

#[test]
fn finish_with_metadata_commits_status_and_report_state_together() {
    // Regression test: analyze() used to call store.finish(Complete) and
    // store.update_metadata(report_state) as two separate transactions, so a
    // crash between them could leave a Complete campaign whose report_state
    // was never written, silently stripping its verified Exact manifest on
    // the next `report`. finish_with_metadata() closes that window by
    // committing both fields atomically.
    let temp = tempdir().unwrap();
    let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();

    let campaign = store
        .begin_or_resume(&seed("sha256:first", "semantic-a"), RefreshMode::Reuse)
        .unwrap();
    store
        .set_phase(&campaign.id, CampaignPhase::Render)
        .unwrap();
    let metadata = serde_json::json!({"report_state": {"marker": "verified-exact"}});
    store
        .finish_with_metadata(&campaign.id, CampaignStatus::Complete, metadata.clone())
        .unwrap();

    let loaded = store.load_campaign(&campaign.id).unwrap();

    assert_eq!(loaded.campaign.status, CampaignStatus::Complete);
    assert_eq!(loaded.metadata, metadata);
}

#[test]
fn intern_elements_assigns_monotonic_ids_per_family_and_campaign() {
    let temp = tempdir().unwrap();
    let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();
    let campaign = store
        .begin_or_resume(&seed("sha256:first", "semantic-a"), RefreshMode::Reuse)
        .unwrap();

    let first = store
        .intern_elements(
            &campaign.id,
            &[
                signal_element(SignalFamily::Regions, "src/lib.rs:1"),
                signal_element(SignalFamily::Regions, "src/lib.rs:2"),
                signal_element(SignalFamily::Branches, "src/lib.rs:1=>true"),
            ],
        )
        .unwrap();
    let second = store
        .intern_elements(
            &campaign.id,
            &[
                signal_element(SignalFamily::Branches, "src/lib.rs:1=>true"),
                signal_element(SignalFamily::Branches, "src/lib.rs:1=>false"),
                signal_element(SignalFamily::Regions, "src/lib.rs:3"),
            ],
        )
        .unwrap();

    assert_eq!(first["src/lib.rs:1"], 1);
    assert_eq!(first["src/lib.rs:2"], 2);
    assert_eq!(first["src/lib.rs:1=>true"], 1);
    assert_eq!(second["src/lib.rs:1=>true"], 1);
    assert_eq!(second["src/lib.rs:1=>false"], 2);
    assert_eq!(second["src/lib.rs:3"], 3);
}

#[test]
fn recent_history_filters_by_environment_and_returns_newest_first() {
    let temp = tempdir().unwrap();
    let path = temp.path().join("cache.sqlite");
    let test_key = test_key("crate::a");

    {
        let mut store = Store::open(&path).unwrap();

        let older = store
            .begin_or_resume(
                &CampaignSeed {
                    fingerprint: CampaignFingerprint("sha256:older".to_owned()),
                    semantic_fingerprint: "semantic-a".to_owned(),
                    environment: environment_key("x86_64", 8),
                    metadata: serde_json::json!({ "label": "older" }),
                },
                RefreshMode::Reuse,
            )
            .unwrap();
        store
            .save_observation(
                &older.id,
                &TestObservation {
                    key: test_key.clone(),
                    outcome: Outcome::Passed,
                    duration_ms: 10,
                    instrumented_duration_ms: Some(12),
                    signals: BTreeMap::new(),
                },
            )
            .unwrap();
        store.finish(&older.id, CampaignStatus::Complete).unwrap();

        let newer = store
            .begin_or_resume(
                &CampaignSeed {
                    fingerprint: CampaignFingerprint("sha256:newer".to_owned()),
                    semantic_fingerprint: "semantic-b".to_owned(),
                    environment: environment_key("x86_64", 8),
                    metadata: serde_json::json!({ "label": "newer" }),
                },
                RefreshMode::Refresh,
            )
            .unwrap();
        store
            .save_observation(
                &newer.id,
                &TestObservation {
                    key: test_key.clone(),
                    outcome: Outcome::Failed,
                    duration_ms: 20,
                    instrumented_duration_ms: Some(24),
                    signals: BTreeMap::new(),
                },
            )
            .unwrap();
        store.finish(&newer.id, CampaignStatus::Complete).unwrap();

        let other_env = store
            .begin_or_resume(
                &CampaignSeed {
                    fingerprint: CampaignFingerprint("sha256:other-env".to_owned()),
                    semantic_fingerprint: "semantic-c".to_owned(),
                    environment: environment_key("aarch64", 8),
                    metadata: serde_json::json!({ "label": "other-env" }),
                },
                RefreshMode::Refresh,
            )
            .unwrap();
        store
            .save_observation(
                &other_env.id,
                &TestObservation {
                    key: test_key.clone(),
                    outcome: Outcome::Passed,
                    duration_ms: 30,
                    instrumented_duration_ms: Some(34),
                    signals: BTreeMap::new(),
                },
            )
            .unwrap();
        store
            .finish(&other_env.id, CampaignStatus::Complete)
            .unwrap();
    }

    let store = Store::open(&path).unwrap();
    let history = store
        .recent_history(&test_key, &environment_key("x86_64", 8), 5)
        .unwrap();

    assert_eq!(history.len(), 2);
    assert_eq!(history[0].semantic_fingerprint, "semantic-b");
    assert_eq!(history[0].outcome, Outcome::Failed);
    assert_eq!(history[0].duration_ms, 20);
    assert_eq!(history[1].semantic_fingerprint, "semantic-a");
    assert_eq!(history[1].outcome, Outcome::Passed);
}

#[test]
fn compute_fingerprints_is_order_independent_but_changes_when_source_bytes_do() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("crate-a/src")).unwrap();
    std::fs::create_dir_all(root.join("crate-b/src")).unwrap();
    std::fs::create_dir_all(root.join("docs")).unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
    std::fs::create_dir_all(root.join(".cargo")).unwrap();
    std::fs::create_dir_all(root.join(".config")).unwrap();
    std::fs::create_dir_all(root.join("target/testsweeper")).unwrap();

    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers=[\"crate-a\",\"crate-b\"]\n",
    )
    .unwrap();
    std::fs::write(root.join("Cargo.lock"), "version = 3\n").unwrap();
    std::fs::write(
        root.join("crate-a/Cargo.toml"),
        "[package]\nname=\"crate-a\"\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("crate-a/src/lib.rs"),
        "pub fn alpha() -> u8 { 1 }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("crate-b/Cargo.toml"),
        "[package]\nname=\"crate-b\"\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("crate-b/src/lib.rs"),
        "pub fn beta() -> u8 { 2 }\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".cargo/config.toml"),
        "[build]\ntarget-dir = \"target\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".config/nextest.toml"),
        "[profile.default]\nfail-fast = false\n",
    )
    .unwrap();
    std::fs::write(root.join("docs/guide.md"), "# ignored\n").unwrap();
    std::fs::write(
        root.join("docs/helper.rs"),
        "pub fn ignored() -> u8 { 7 }\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".git/ignored.rs"),
        "pub fn ignored() -> u8 { 9 }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("target/testsweeper/ignored.rs"),
        "pub fn ignored() -> u8 { 9 }\n",
    )
    .unwrap();

    let input_a = fingerprint_input(vec![
        root.to_path_buf(),
        root.join("docs"),
        root.join("target"),
        root.join(".git"),
    ]);
    let first = compute_fingerprints(&input_a).unwrap();

    let input_b = fingerprint_input(vec![
        root.join("crate-a/src"),
        root.join("crate-b/src"),
        root.join(".cargo/config.toml"),
        root.join(".config/nextest.toml"),
    ]);
    let same = compute_fingerprints(&input_b).unwrap();

    assert_eq!(first.semantic, same.semantic);
    assert_eq!(first.campaign, same.campaign);

    std::fs::write(
        root.join("docs/helper.rs"),
        "pub fn ignored() -> u8 { 8 }\n",
    )
    .unwrap();
    let unchanged = compute_fingerprints(&input_a).unwrap();

    assert_eq!(first.semantic, unchanged.semantic);
    assert_eq!(first.campaign, unchanged.campaign);

    std::fs::write(
        root.join("crate-b/src/lib.rs"),
        "pub fn beta() -> u8 { 3 }\n",
    )
    .unwrap();
    let changed = compute_fingerprints(&input_b).unwrap();

    assert_ne!(first.semantic, changed.semantic);
    assert_ne!(first.campaign, changed.campaign);
}

#[test]
fn compute_fingerprints_keeps_semantic_digest_but_changes_campaign_digest_when_environment_changes()
{
    let temp = tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname=\"demo\"\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn demo() {}\n").unwrap();

    let linux = compute_fingerprints(&FingerprintInput {
        files: vec![root.to_path_buf()],
        cargo_args: vec!["--workspace".to_owned()],
        environment: BTreeMap::from([
            (
                "CARGO_BUILD_TARGET".to_owned(),
                "x86_64-unknown-linux-gnu".to_owned(),
            ),
            ("CARGO_PROFILE".to_owned(), "release".to_owned()),
        ]),
        tool_versions: BTreeMap::from([("cargo".to_owned(), "cargo 1.92.0".to_owned())]),
        coverage_options: BTreeMap::from([("mode".to_owned(), "regions".to_owned())]),
    })
    .unwrap();
    let darwin = compute_fingerprints(&FingerprintInput {
        files: vec![root.to_path_buf()],
        cargo_args: vec!["--workspace".to_owned()],
        environment: BTreeMap::from([
            (
                "CARGO_BUILD_TARGET".to_owned(),
                "aarch64-apple-darwin".to_owned(),
            ),
            ("CARGO_PROFILE".to_owned(), "release".to_owned()),
        ]),
        tool_versions: BTreeMap::from([("cargo".to_owned(), "cargo 1.92.0".to_owned())]),
        coverage_options: BTreeMap::from([("mode".to_owned(), "regions".to_owned())]),
    })
    .unwrap();

    assert_eq!(linux.semantic, darwin.semantic);
    assert_ne!(linux.campaign, darwin.campaign);
}

#[test]
fn compute_fingerprints_preserves_cargo_argument_order_and_repetitions() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname=\"demo\"\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn demo() {}\n").unwrap();

    let mut ordered = fingerprint_input(vec![root.to_path_buf()]);
    ordered.cargo_args = vec![
        "--package".to_owned(),
        "alpha".to_owned(),
        "--features".to_owned(),
        "first".to_owned(),
        "--features".to_owned(),
        "second".to_owned(),
    ];
    let mut reordered = ordered.clone();
    reordered.cargo_args.swap(1, 3);
    let mut missing_repeat = ordered.clone();
    missing_repeat.cargo_args.truncate(4);

    let ordered = compute_fingerprints(&ordered).unwrap();
    let reordered = compute_fingerprints(&reordered).unwrap();
    let missing_repeat = compute_fingerprints(&missing_repeat).unwrap();

    assert_ne!(ordered.semantic, reordered.semantic);
    assert_ne!(ordered.campaign, reordered.campaign);
    assert_ne!(ordered.semantic, missing_repeat.semantic);
    assert_ne!(ordered.campaign, missing_repeat.campaign);
}

#[test]
fn compute_fingerprints_uses_honest_host_target_when_build_target_is_unset() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname=\"demo\"\nversion=\"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(root.join("src/lib.rs"), "pub fn demo() {}\n").unwrap();

    let fingerprints = compute_fingerprints(&FingerprintInput {
        files: vec![root.join("src")],
        cargo_args: vec!["--workspace".to_owned()],
        environment: BTreeMap::from([("CARGO_PROFILE".to_owned(), "debug".to_owned())]),
        tool_versions: BTreeMap::from([("cargo".to_owned(), "cargo 1.92.0".to_owned())]),
        coverage_options: BTreeMap::new(),
    })
    .unwrap();

    assert_eq!(fingerprints.environment.target_triple, "host");
    assert_ne!(
        fingerprints.environment.target_triple,
        fingerprints.environment.architecture
    );
}

#[test]
fn compute_fingerprints_tracks_rust_files_under_nonstandard_target_roots() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    std::fs::create_dir_all(root.join("bin/tool")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname=\"demo\"\nversion=\"0.1.0\"\nedition=\"2021\"\n\n[[bin]]\nname=\"tool\"\npath=\"bin/tool/main.rs\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("bin/tool/main.rs"),
        "mod helper;\nfn main() { helper::run(); }\n",
    )
    .unwrap();
    std::fs::write(root.join("bin/tool/helper.rs"), "pub fn run() {}\n").unwrap();

    let first = compute_fingerprints(&fingerprint_input(vec![root.to_path_buf()])).unwrap();

    std::fs::write(
        root.join("bin/tool/helper.rs"),
        "pub fn run() { println!(\"changed\"); }\n",
    )
    .unwrap();

    let changed = compute_fingerprints(&fingerprint_input(vec![root.to_path_buf()])).unwrap();

    assert_ne!(first.semantic, changed.semantic);
    assert_ne!(first.campaign, changed.campaign);
}

fn seed(fingerprint: &str, semantic_fingerprint: &str) -> CampaignSeed {
    CampaignSeed {
        fingerprint: CampaignFingerprint(fingerprint.to_owned()),
        semantic_fingerprint: semantic_fingerprint.to_owned(),
        environment: environment_key("x86_64", 8),
        metadata: serde_json::json!({ "seed": fingerprint }),
    }
}

fn environment_key(architecture: &str, cpu_count: usize) -> EnvironmentKey {
    EnvironmentKey {
        os: "linux".to_owned(),
        architecture: architecture.to_owned(),
        target_triple: format!("{architecture}-unknown-linux-gnu"),
        cargo_profile: "debug".to_owned(),
        cpu_count,
    }
}

fn observation(name: &str, outcome: Outcome, duration_ms: u64) -> TestObservation {
    TestObservation {
        key: test_key(name),
        outcome,
        duration_ms,
        instrumented_duration_ms: Some(duration_ms + 5),
        signals: BTreeMap::from([(SignalFamily::Regions, vec![1, 2, 3])]),
    }
}

fn signal_element(family: SignalFamily, canonical_key: &str) -> SignalElementDescriptor {
    SignalElementDescriptor {
        family,
        canonical_key: canonical_key.to_owned(),
        display: BTreeMap::from([("label".to_owned(), canonical_key.to_owned())]),
    }
}

fn test_key(name: &str) -> TestKey {
    TestKey {
        package_id: "pkg:demo".to_owned(),
        target_kind: "lib".to_owned(),
        target_name: "demo".to_owned(),
        binary_id: "demo".to_owned(),
        name: name.to_owned(),
        build_platform: BuildPlatform::Host,
    }
}

fn fingerprint_input(files: Vec<std::path::PathBuf>) -> FingerprintInput {
    FingerprintInput {
        files,
        cargo_args: vec!["--workspace".to_owned(), "--all-features".to_owned()],
        environment: BTreeMap::from([
            ("RUSTFLAGS".to_owned(), "-Cdebuginfo=0".to_owned()),
            (
                "CARGO_BUILD_TARGET".to_owned(),
                "x86_64-unknown-linux-gnu".to_owned(),
            ),
            ("CARGO_PROFILE".to_owned(), "debug".to_owned()),
        ]),
        tool_versions: BTreeMap::from([
            ("cargo".to_owned(), "cargo 1.92.0".to_owned()),
            ("llvm-cov".to_owned(), "llvm-cov 21.1.0".to_owned()),
        ]),
        coverage_options: BTreeMap::from([
            ("branch_mode".to_owned(), "off".to_owned()),
            ("include_glob".to_owned(), "src/**".to_owned()),
        ]),
    }
}
