use std::collections::BTreeMap;

use tempfile::tempdir;
use testsweeper::artifact::{
    AnalysisArtifactV1, ArtifactEnvelope, CampaignPhaseV1, CampaignStatusV1, CampaignV1,
    MutationSummaryV1, OutcomeV1, ParetoPointV1, PortfolioNameV1, PortfolioV1, SignalFamilyV1,
    TestObservationV1,
};
use testsweeper::model::BuildPlatform;
use testsweeper::report::{render_terminal, write_portfolio_manifests};

#[test]
fn complete_summary_leads_with_verified_savings() {
    let text = render_terminal(&complete_fixture(), false).unwrap();

    assert!(text.contains("Exact (verified)"));
    assert!(text.contains("214 / 842 tests"));
    assert!(text.contains("2.25s vs 9.00s full observed wall time"));
    assert!(text.contains("2.14s selected vs 8.42s full baseline"));
    assert!(text.contains("100.00% regions"));
    assert!(text.contains("Reports:"));
}

#[test]
fn incomplete_summary_never_uses_exact_label() {
    let text = render_terminal(&incomplete_fixture(), false).unwrap();

    assert!(!text.contains("Exact (verified)"));
    assert!(text.contains("INCOMPLETE"));
}

#[test]
fn failed_validation_falls_back_to_estimated_work_instead_of_zero_sentinel() {
    // Mirrors the real production shape written by workflow.rs when Exact
    // validation fails: status Incomplete, validation Some with
    // verified: false and observed_wall_time_ms: 0 (the suite never ran).
    let mut artifact = fixture(CampaignStatusV1::Incomplete, false);
    if let Some(validation) = artifact.analysis.validation.as_mut() {
        validation.observed_wall_time_ms = 0;
    }

    let text = render_terminal(&artifact, false).unwrap();

    assert!(!text.contains("0ms vs"));
    assert!(text.contains("2.14s vs 9.00s full observed wall time"));
}

#[test]
fn summary_states_recommendations_are_evidence_bound_not_deletion_instructions() {
    let text = render_terminal(&complete_fixture(), false).unwrap();

    assert!(text.contains("Recommendations are evidence-bound campaign candidates"));
    assert!(text.contains("not test deletion instructions"));
}

#[test]
fn mutation_quality_appears_when_present_and_is_silent_when_absent() {
    let mut with_quality = complete_fixture();
    with_quality.analysis.tests[0].mutation_quality = Some(0.75);
    with_quality.analysis.mutation_summary = Some(MutationSummaryV1 {
        generated: 12,
        tested: 10,
        dropped_by_budget: 2,
    });

    let text = render_terminal(&with_quality, false).unwrap();

    assert!(text.contains("mutation") || text.contains("quality"));
    assert!(text.contains("test_000"));
    assert!(text.contains("75.00%"));
    assert!(
        text.contains("fixture-bin::test_000"),
        "per-test lines must include the binary id, not just the bare test \
         name, so two tests with the same name in different binaries aren't \
         indistinguishable in the report: {text}"
    );
    assert!(
        text.contains("12 mutants generated"),
        "expected the generated count to appear"
    );
    assert!(
        text.contains("10 tested"),
        "expected the tested count to appear"
    );
    assert!(
        text.contains("2 dropped by budget"),
        "expected the dropped-by-budget count to appear"
    );

    let without_quality = complete_fixture();
    let text = render_terminal(&without_quality, false).unwrap();

    assert!(!text.contains("mutation") && !text.contains("quality"));
}

#[test]
fn portfolio_manifests_are_portable_sorted_and_collision_free() {
    let temp = tempdir().unwrap();
    let paths = write_portfolio_manifests(&complete_fixture(), temp.path()).unwrap();

    assert_eq!(paths.len(), 4);
    assert_eq!(
        paths[&PortfolioNameV1::Exact].file_name().unwrap(),
        "portfolio-exact.json"
    );
    assert_eq!(
        paths[&PortfolioNameV1::P99].file_name().unwrap(),
        "portfolio-p99.json"
    );

    let manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&paths[&PortfolioNameV1::Exact]).unwrap()).unwrap();
    assert_eq!(manifest["schema_major"], 1);
    assert_eq!(manifest["campaign_id"], "campaign-complete");
    assert_eq!(manifest["campaign_fingerprint"], "fingerprint-complete");
    assert_eq!(manifest["portfolio_name"], "exact");
    assert_eq!(manifest["validation_status"], "verified");
    assert_eq!(manifest["tests"].as_array().unwrap().len(), 214);
    assert_eq!(manifest["tests"][0]["name"], "test_000");
    assert_eq!(manifest["tests"][213]["name"], "test_213");
    assert!(manifest.get("filterset").is_none());
    assert!(
        manifest["all_observed_tests"].is_array(),
        "manifest must carry the full observed-test set, not just this portfolio's selection"
    );
    assert_eq!(
        manifest["all_observed_tests"].as_array().unwrap().len(),
        842,
        "all_observed_tests must carry every test the campaign observed (842), not just this portfolio's 214 selected tests: {manifest}"
    );
    assert!(
        manifest["all_observed_tests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|test| test["name"] == "test_500"),
        "all_observed_tests must include tests outside the Exact portfolio's 0..214 selection (e.g. test_500), not just selected ones: {manifest}"
    );
}

fn complete_fixture() -> ArtifactEnvelope {
    fixture(CampaignStatusV1::Complete, true)
}

fn incomplete_fixture() -> ArtifactEnvelope {
    let mut artifact = fixture(CampaignStatusV1::Incomplete, false);
    artifact.analysis.validation = None;
    artifact
}

fn fixture(status: CampaignStatusV1, exact_verified: bool) -> ArtifactEnvelope {
    ArtifactEnvelope::v1(AnalysisArtifactV1 {
        campaign: CampaignV1 {
            id: if status == CampaignStatusV1::Complete {
                "campaign-complete".to_owned()
            } else {
                "campaign-incomplete".to_owned()
            },
            fingerprint: if status == CampaignStatusV1::Complete {
                "fingerprint-complete".to_owned()
            } else {
                "fingerprint-incomplete".to_owned()
            },
            phase: CampaignPhaseV1::Render,
            status,
        },
        baseline_wall_time_ms: Some(9_000),
        tests: (0..842)
            .map(|index| TestObservationV1 {
                key: test_key(index),
                outcome: OutcomeV1::Passed,
                duration_ms: 10,
                instrumented_duration_ms: Some(15),
                signals: BTreeMap::new(),
                mutation_quality: None,
            })
            .collect(),
        signal_elements: Vec::new(),
        portfolios: vec![
            portfolio(PortfolioNameV1::Exact, 214, 2_140, exact_verified, 842),
            portfolio(PortfolioNameV1::P99, 160, 1_600, false, 832),
            portfolio(PortfolioNameV1::P95, 120, 1_200, false, 800),
            portfolio(PortfolioNameV1::P90, 90, 900, false, 760),
        ],
        pareto: vec![
            pareto_point(90, 900, 760),
            pareto_point(120, 1_200, 800),
            pareto_point(160, 1_600, 832),
            pareto_point(214, 2_140, 842),
        ],
        validation: Some(testsweeper::artifact::ValidationV1 {
            verified: exact_verified,
            expected: BTreeMap::from([(SignalFamilyV1::Regions, 842)]),
            missing: BTreeMap::new(),
            unexpected: BTreeMap::new(),
            observed_wall_time_ms: 2_250,
        }),
        diagnostics: Vec::new(),
        mutation_summary: None,
    })
}

fn portfolio(
    name: PortfolioNameV1,
    selected_count: usize,
    estimated_work_ms: u64,
    verified: bool,
    covered_regions: u64,
) -> PortfolioV1 {
    let mut selected = (0..selected_count).rev().map(test_key).collect::<Vec<_>>();
    selected.sort();
    PortfolioV1 {
        name,
        selected,
        estimated_work_ms,
        covered: BTreeMap::from([(SignalFamilyV1::Regions, covered_regions)]),
        observable: BTreeMap::from([(SignalFamilyV1::Regions, 842)]),
        verified,
        evidence: Vec::new(),
    }
}

fn pareto_point(
    selected_count: usize,
    estimated_work_ms: u64,
    covered_regions: u64,
) -> ParetoPointV1 {
    let mut selected = (0..selected_count).rev().map(test_key).collect::<Vec<_>>();
    selected.sort();
    ParetoPointV1 {
        selected,
        estimated_work_ms,
        covered: BTreeMap::from([(SignalFamilyV1::Regions, covered_regions)]),
        observable: BTreeMap::from([(SignalFamilyV1::Regions, 842)]),
    }
}

fn test_key(index: usize) -> testsweeper::artifact::TestKeyV1 {
    testsweeper::artifact::TestKeyV1 {
        package_id: "pkg:testsweeper-fixture".to_owned(),
        target_kind: "lib".to_owned(),
        target_name: "testsweeper_fixture".to_owned(),
        binary_id: "fixture-bin".to_owned(),
        name: format!("test_{index:03}"),
        build_platform: BuildPlatform::Host.into(),
    }
}
