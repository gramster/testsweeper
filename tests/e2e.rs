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

fn copy_fixture_workspace(destination: &std::path::Path) {
    let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/workspace");
    let _ = std::fs::remove_dir_all(destination);
    std::fs::create_dir_all(destination.join("src")).unwrap();
    std::fs::create_dir_all(destination.join("tests")).unwrap();
    for relative in ["Cargo.toml", "src/lib.rs", "tests/integration.rs"] {
        std::fs::copy(source.join(relative), destination.join(relative)).unwrap();
    }
}
