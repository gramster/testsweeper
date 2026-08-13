use assert_cmd::Command;
use testsweeper::artifact::{PortfolioNameV1, load_json};
use testsweeper::optimize::quality_scores;
use testsweeper::store::Store;

#[test]
#[ignore = "requires cargo-nextest, cargo-llvm-cov, llvm-tools-preview, and cargo-mutants; set TESTSWEEPER_E2E=1"]
fn mutate_scores_and_reorders_the_ambiguous_middle() {
    if std::env::var("TESTSWEEPER_E2E").as_deref() != Ok("1") {
        eprintln!("skipping: set TESTSWEEPER_E2E=1 to run the real-tool fixture");
        return;
    }

    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/testsweeper/e2e-fixtures/mutate");
    copy_fixture_workspace(&workspace);
    let work_dir = workspace.join("target/testsweeper");

    Command::cargo_bin("testsweeper")
        .unwrap()
        .current_dir(&workspace)
        .args(["analyze", "--manifest-path", "Cargo.toml"])
        .assert()
        .success();

    let artifact = load_json(work_dir.join("artifact.json")).unwrap();
    assert!(
        artifact
            .analysis
            .validation
            .as_ref()
            .expect("analyze certifies Exact")
            .verified
    );

    let mutate = Command::cargo_bin("testsweeper")
        .unwrap()
        .current_dir(&workspace)
        .args(["mutate", "--include-mandatory"])
        .assert()
        .success();
    let summary = String::from_utf8(mutate.get_output().stdout.clone()).unwrap();
    assert!(
        summary.contains("mutate:"),
        "mutate prints a summary line: {summary}"
    );

    // The real source tree must be byte-identical: every apply/revert happens
    // in the scratch copy, never here.
    for relative in ["Cargo.toml", "src/lib.rs", "tests/integration.rs"] {
        assert_eq!(
            std::fs::read(workspace.join(relative)).unwrap(),
            std::fs::read(fixture_source().join(relative)).unwrap(),
            "mutate must not modify {relative} in the real workspace"
        );
    }

    let store = Store::open(work_dir.join("cache.sqlite")).unwrap();
    let campaign_id = store.latest_campaign_id().unwrap().unwrap();
    let mutants = store.stored_mutants(&campaign_id).unwrap();
    assert!(
        !mutants.is_empty(),
        "mutants covering the scored bucket's spans are stored: {summary}"
    );
    let results = store.mutant_results(&campaign_id).unwrap();
    assert!(
        !results.is_empty(),
        "every stored mutant is tested against its candidate tests: {summary}"
    );
    let scores = quality_scores(&results);
    assert!(
        scores.values().any(|score| *score > 0.0),
        "at least one test kills at least one mutant: {scores:?}"
    );

    // The re-persisted artifact must keep the campaign's Exact certification:
    // mutate does not re-run coverage validation, so dropping the stored
    // validation state here would silently un-verify a certified campaign and
    // delete its runnable Exact manifest.
    let artifact = load_json(work_dir.join("artifact.json")).unwrap();
    assert!(
        artifact
            .analysis
            .validation
            .as_ref()
            .expect("validation state survives mutate")
            .verified
    );
    let exact = artifact
        .analysis
        .portfolios
        .iter()
        .find(|portfolio| portfolio.name == PortfolioNameV1::Exact)
        .expect("Exact portfolio is present");
    assert!(exact.verified);
    assert!(work_dir.join("portfolio-exact.json").exists());

    // `report` re-renders from the stored report state, which mutate rewrote.
    let report = Command::cargo_bin("testsweeper")
        .unwrap()
        .current_dir(&workspace)
        .args(["report"])
        .assert()
        .success();
    let report = String::from_utf8(report.get_output().stdout.clone()).unwrap();
    assert!(report.contains("Exact"), "report renders: {report}");

    // Resumability: a second run reuses the stored mutants and skips every
    // (mutant, test) pair already recorded, so nothing is tested again.
    let resumed = Command::cargo_bin("testsweeper")
        .unwrap()
        .current_dir(&workspace)
        .args(["mutate", "--include-mandatory"])
        .assert()
        .success();
    let resumed = String::from_utf8(resumed.get_output().stdout.clone()).unwrap();
    assert!(
        resumed.contains("0 tested"),
        "a resumed run skips already-completed pairs: {resumed}"
    );
    assert_eq!(
        store.stored_mutants(&campaign_id).unwrap().len(),
        mutants.len(),
        "a resumed run reuses the stored mutant set"
    );
}

/// Directly exercises the property the timeout mechanism exists for: a test
/// that genuinely never returns must still resolve to a Killed outcome in
/// bounded time, with the real OS process actually gone afterward -- not
/// left running as an orphan (nextest owns and can reach its own child;
/// `SystemRunner`'s own `child.kill()` cannot, since the test binary is
/// nextest's child, not `SystemRunner`'s). Unlike `mutate_scores_and_
/// reorders_the_ambiguous_middle` above, this doesn't depend on cargo-mutants
/// happening to generate a mutation that causes a hang -- the fixture's test
/// hangs unconditionally, so the property under test is exercised every run,
/// not probabilistically.
#[test]
#[ignore = "requires cargo-nextest; set TESTSWEEPER_E2E=1"]
fn a_genuinely_hanging_candidate_is_terminated_and_scored_killed() {
    if std::env::var("TESTSWEEPER_E2E").as_deref() != Ok("1") {
        eprintln!("skipping: set TESTSWEEPER_E2E=1 to run the real-tool fixture");
        return;
    }

    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/testsweeper/e2e-fixtures/mutate-hang");
    write_hanging_fixture(&workspace);
    let scratch = workspace.parent().unwrap().join("mutate-hang-scratch");

    let build = assert_cmd::Command::new("cargo")
        .current_dir(&workspace)
        .args(["build", "--tests"])
        .assert()
        .success();
    drop(build);

    let scratch = testsweeper::rust::ScratchWorkspace::prepare(&workspace, &scratch).unwrap();
    // A real, trivially-applicable diff (touches a doc comment, not the
    // hanging loop itself) -- what's mutated is irrelevant here; only that
    // `run_mutant`'s apply/build/test/revert cycle runs for real.
    let mutant = testsweeper::rust::GeneratedMutant {
        mutant_id: "src/lib.rs:1:1: no-op".to_owned(),
        file: "src/lib.rs".to_owned(),
        span: testsweeper::rust::SourceSpan::new(1, 1, 1, 1),
        genre: "FnValue".to_owned(),
        diff: "--- src/lib.rs\n+++ src/lib.rs\n@@ -1 +1 @@\n-// original\n+// mutated\n".to_owned(),
    };
    let candidate = testsweeper::rust::DiscoveredTest {
        key: testsweeper::model::TestKey {
            package_id: "hang-fixture".to_owned(),
            target_kind: "lib".to_owned(),
            target_name: "hang_fixture".to_owned(),
            binary_id: "hang_fixture".to_owned(),
            name: "hangs_forever".to_owned(),
            build_platform: testsweeper::model::BuildPlatform::Host,
        },
        binary_path: workspace.join("target/debug/hang_fixture"),
        cwd: workspace.clone(),
        ignored: false,
    };

    let started = std::time::Instant::now();
    let results = testsweeper::rust::run_mutant(
        &testsweeper::process::SystemRunner,
        &scratch,
        &mutant,
        &[candidate],
        &[],
        &scratch.root.join("mutate-config"),
    )
    .unwrap();
    let elapsed = started.elapsed();

    assert_eq!(results.len(), 1);
    assert_eq!(
        results[0].1,
        testsweeper::store::MutantOutcome::Killed,
        "a hanging candidate must be scored Killed, not left unscored or aborted"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(80),
        "nextest's own slow-timeout (45s) must resolve this well before the 90s outer \
         backstop; took {elapsed:?}"
    );

    // The real proof this isn't just "the outer process died": the actual
    // test binary process, nextest's child (not SystemRunner's), must not
    // still be running as an orphan.
    let ps = std::process::Command::new("ps")
        .args(["-eo", "ppid,command"])
        .output()
        .unwrap();
    let ps_output = String::from_utf8_lossy(&ps.stdout);
    assert!(
        !ps_output
            .lines()
            .any(|line| line.trim_start().starts_with("1 ") && line.contains("hang_fixture")),
        "the hung test binary must not survive as an orphan reparented to init: {ps_output}"
    );
}

fn write_hanging_fixture(root: &std::path::Path) {
    let _ = std::fs::remove_dir_all(root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"hang-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "// original\n\n#[test]\nfn hangs_forever() {\n    loop {\n        std::thread::sleep(std::time::Duration::from_millis(50));\n    }\n}\n",
    )
    .unwrap();
}

fn fixture_source() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspace")
}

fn copy_fixture_workspace(destination: &std::path::Path) {
    let source = fixture_source();
    let _ = std::fs::remove_dir_all(destination);
    std::fs::create_dir_all(destination.join("src")).unwrap();
    std::fs::create_dir_all(destination.join("tests")).unwrap();
    for relative in ["Cargo.toml", "src/lib.rs", "tests/integration.rs"] {
        std::fs::copy(source.join(relative), destination.join(relative)).unwrap();
    }
}
