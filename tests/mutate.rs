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
