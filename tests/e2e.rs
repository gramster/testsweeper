use assert_cmd::Command;
use testsweeper::artifact::{PortfolioNameV1, load_json};

#[test]
#[ignore = "requires cargo-nextest, cargo-llvm-cov, and llvm-tools-preview; set TESTSWEEPER_E2E=1"]
fn analyzes_fixture_workspace_and_certifies_exact_without_ignored_tests() {
    if std::env::var("TESTSWEEPER_E2E").as_deref() != Ok("1") {
        eprintln!("skipping: set TESTSWEEPER_E2E=1 to run the real-tool fixture");
        return;
    }

    let branch = std::env::var("TESTSWEEPER_BRANCH_E2E").as_deref() == Ok("1");
    analyze_fixture(branch);
}

fn analyze_fixture(branch: bool) {
    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/testsweeper/e2e-fixtures")
        .join(if branch { "nightly" } else { "stable" });
    copy_fixture_workspace(&workspace);
    let artifact_path = workspace.join("target/testsweeper/artifact.json");
    let report_path = workspace.join("target/testsweeper/index.html");

    let mut command = Command::cargo_bin("testsweeper").unwrap();
    command
        .current_dir(&workspace)
        .args(["analyze", "--manifest-path", "Cargo.toml"]);
    if branch {
        command.arg("--branch");
    }
    command.assert().success();

    let artifact = load_json(&artifact_path).unwrap();
    let exact = artifact
        .analysis
        .portfolios
        .iter()
        .find(|portfolio| portfolio.name == PortfolioNameV1::Exact)
        .expect("Exact portfolio is present");

    assert!(exact.verified);
    assert!(
        artifact
            .analysis
            .validation
            .as_ref()
            .expect("validation is present")
            .verified
    );
    assert!(
        artifact
            .analysis
            .tests
            .iter()
            .all(|test| test.key.name != "ignored_test_is_not_part_of_discovery")
    );
    let html = std::fs::read_to_string(report_path).unwrap();
    assert!(html.contains("id=\"testsweeper-data\""));
    assert!(!html.contains("<script src="));
    assert!(!html.contains("<link rel=\"stylesheet\""));
}

#[test]
#[ignore = "requires cargo-nextest, cargo-llvm-cov, and llvm-tools-preview; set TESTSWEEPER_E2E=1"]
fn run_includes_a_test_written_after_the_last_analyze() {
    if std::env::var("TESTSWEEPER_E2E").as_deref() != Ok("1") {
        eprintln!("skipping: set TESTSWEEPER_E2E=1 to run the real-tool fixture");
        return;
    }

    let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target/testsweeper/e2e-fixtures/run-new-tests");
    copy_fixture_workspace(&workspace);

    Command::cargo_bin("testsweeper")
        .unwrap()
        .current_dir(&workspace)
        .args(["analyze", "--manifest-path", "Cargo.toml"])
        .assert()
        .success();

    // A test that did not exist when analyze ran. It deliberately FAILS, so
    // that the exit status of `run` is live proof of whether nextest actually
    // executed it -- a passing injected test can't distinguish "genuinely ran"
    // from "silently excluded but everything else still passed."
    let lib_rs = workspace.join("src/lib.rs");
    let mut contents = std::fs::read_to_string(&lib_rs).unwrap();
    contents.push_str(
        "\n#[test]\nfn brand_new_test_written_after_analyze() {\n    assert_eq!(2 + 2, 5);\n}\n",
    );
    std::fs::write(&lib_rs, contents).unwrap();

    // Writing the new test above changed src/lib.rs, which changes the
    // campaign fingerprint (it hashes every workspace source file's bytes --
    // see PortfolioFingerprintInputs/compute_fingerprints). `run` checks that
    // fingerprint before it ever gets to new-test-inclusion, so any source
    // edit -- including adding a test -- makes the portfolio "stale" and
    // `--allow-stale` is required regardless of this feature. That check is
    // pre-existing and orthogonal to new-test inclusion; it's exercised here,
    // not bypassed.
    //
    // With new-test inclusion active, nextest must actually run the new
    // (failing) test, so `run` must fail. If the new test were silently
    // excluded, `run` would succeed instead -- so this exit-status assertion
    // is live proof of execution, not just of filter-construction state.
    let output = Command::cargo_bin("testsweeper")
        .unwrap()
        .current_dir(&workspace)
        .args(["run", "p95", "--allow-stale"])
        .assert()
        .failure();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    assert!(
        stderr.contains("including tests new since last analyze"),
        "run must report new-test inclusion was active: {stderr}"
    );

    // --known-only must NOT run the new (failing) test, so `run` must
    // succeed. If nextest ran it anyway, this command would fail too -- so
    // this exit-status assertion is live proof of exclusion, not just of the
    // Disabled-arm message below.
    let output = Command::cargo_bin("testsweeper")
        .unwrap()
        .current_dir(&workspace)
        .args(["run", "p95", "--known-only", "--allow-stale"])
        .assert()
        .success();
    let stderr = String::from_utf8(output.get_output().stderr.clone()).unwrap();
    assert!(
        stderr.contains("new-test inclusion disabled"),
        "--known-only must report new-test inclusion was disabled: {stderr}"
    );
}

fn copy_fixture_workspace(destination: &std::path::Path) {
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspace");
    let _ = std::fs::remove_dir_all(destination);
    std::fs::create_dir_all(destination.join("src")).unwrap();
    std::fs::create_dir_all(destination.join("tests")).unwrap();
    for relative in ["Cargo.toml", "src/lib.rs", "tests/integration.rs"] {
        std::fs::copy(source.join(relative), destination.join(relative)).unwrap();
    }
}
