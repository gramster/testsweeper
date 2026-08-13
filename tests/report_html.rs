use tempfile::tempdir;
use testsweeper::artifact::{ArtifactEnvelope, CampaignStatusV1, load_json};
use testsweeper::report::{HtmlRenderer, Renderer, render_html, write_all_renderers};

#[test]
fn html_is_self_contained_and_omits_source_and_test_output() {
    let html = render_html(&complete_fixture()).unwrap();

    assert!(html.contains("data-view=\"overview\""));
    assert!(html.contains("data-view=\"portfolios\""));
    assert!(!html.contains("<script src="));
    assert!(!html.contains("<link rel=\"stylesheet\""));
    assert!(!html.contains("https://"));
    assert!(!html.contains("SECRET TEST OUTPUT"));
}

#[test]
fn failed_validation_does_not_render_zero_sentinel_as_measured_wall_time() {
    // Mirrors the real production shape written by workflow.rs when Exact
    // validation fails: status Incomplete, validation Some with
    // verified: false and observed_wall_time_ms: 0 (the suite never ran).
    let mut artifact = complete_fixture();
    artifact.analysis.campaign.status = CampaignStatusV1::Incomplete;
    if let Some(validation) = artifact.analysis.validation.as_mut() {
        validation.verified = false;
        validation.observed_wall_time_ms = 0;
    }

    let html = render_html(&artifact).unwrap();
    let data = embedded_data(&html);
    let runs = data["runs"].as_array().unwrap();
    let wall_time_row = runs
        .iter()
        .find(|row| row["label"] == "Observed Exact wall time")
        .unwrap();

    assert_eq!(wall_time_row["value"], "not measured (validation failed)");
}

#[test]
fn explorer_has_five_accessible_views_and_a_restrictive_csp() {
    let html = render_html(&complete_fixture()).unwrap();

    assert!(html.contains("<aside"));
    assert!(html.contains("role=\"tablist\""));
    assert_eq!(html.matches("<button role=\"tab\"").count(), 5);
    assert_eq!(html.matches("<section role=\"tabpanel\"").count(), 5);
    for view in ["overview", "portfolios", "tests", "coverage", "runs"] {
        assert!(html.contains(&format!("data-view=\"{view}\"")));
    }
    assert!(html.contains(
        "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; img-src data:"
    ));
    assert!(html.contains("@media (prefers-color-scheme: dark)"));
    assert!(html.contains("@media (max-width: 42rem)"));
}

#[test]
fn embedded_projection_contains_explorer_summaries_not_the_raw_matrix() {
    let html = HtmlRenderer.render(&complete_fixture()).unwrap();
    let data = embedded_data(&html);

    assert_eq!(data["status"], "complete");
    assert_eq!(data["overview"]["campaign_id"], "campaign-001");
    assert_eq!(data["overview"]["total_tests"], 2);
    assert_eq!(data["overview"]["exact_tests"], 2);
    assert_eq!(data["portfolios"].as_array().unwrap().len(), 2);
    assert_eq!(data["tests"].as_array().unwrap().len(), 2);
    assert_eq!(data["tests"][0]["name"], "parser_handles_valid_syntax");
    assert_eq!(data["tests"][0]["stability"], "stable");
    assert_eq!(data["tests"][0]["memberships"][0], "Exact");
    assert!(
        data["tests"][1]["dominated_by"]
            .as_str()
            .unwrap()
            .contains("parser_handles_valid_syntax")
    );
    assert_eq!(data["coverage"].as_array().unwrap().len(), 2);
    assert_eq!(data["runs"][0]["label"], "Campaign ID");
    let diagnostic = data["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .find(|diagnostic| diagnostic["code"] == "captured_output")
        .unwrap();
    assert!(diagnostic.get("detail_path").is_none());
    assert!(data.get("signal_elements").is_none());
    assert!(data["tests"][0].get("signals").is_none());
}

#[test]
fn embedded_json_escapes_html_delimiters_and_javascript_line_separators() {
    let mut artifact = complete_fixture();
    artifact.analysis.campaign.fingerprint =
        "</script><script>alert('&')</script>\u{2028}\u{2029}".to_owned();

    let html = render_html(&artifact).unwrap();
    let json = embedded_json(&html);

    assert!(!json.contains('<'));
    assert!(!json.contains('>'));
    assert!(!json.contains('&'));
    assert!(!json.contains('\u{2028}'));
    assert!(!json.contains('\u{2029}'));
    assert!(json.contains("\\u003c/script\\u003e"));
    assert_eq!(
        embedded_data(&html)["overview"]["fingerprint"],
        "</script><script>alert('&')</script>\u{2028}\u{2029}"
    );
}

#[test]
fn mutation_quality_appears_in_the_embedded_projection_when_present() {
    let mut artifact = complete_fixture();
    artifact.analysis.tests[0].mutation_quality = Some(0.75);
    artifact.analysis.mutation_summary = Some(testsweeper::artifact::MutationSummaryV1 {
        generated: 12,
        tested: 10,
        dropped_by_budget: 2,
    });

    let html = render_html(&artifact).unwrap();
    let data = embedded_data(&html);

    assert_eq!(data["tests"][0]["mutation_quality"], 75.0);
    assert_eq!(data["mutation_summary"]["generated"], 12);
    assert_eq!(data["mutation_summary"]["tested"], 10);
    assert_eq!(data["mutation_summary"]["dropped_by_budget"], 2);
}

#[test]
fn mutation_quality_is_absent_and_report_is_unaffected_when_no_mutate_run_has_happened() {
    let artifact = complete_fixture();

    let html = render_html(&artifact).unwrap();
    let data = embedded_data(&html);

    assert!(data["mutation_summary"].is_null());
    assert!(data["tests"][0]["mutation_quality"].is_null());
    assert!(data["tests"][1]["mutation_quality"].is_null());
}

#[test]
fn compact_fixture_is_small_and_rendering_is_deterministic() {
    let artifact = complete_fixture();
    let first = render_html(&artifact).unwrap();
    let second = render_html(&artifact).unwrap();

    assert_eq!(first, second);
    assert!(
        first.len() < 256 * 1024,
        "fixture report was {} bytes",
        first.len()
    );
}

#[test]
fn writes_browser_fixture() {
    let html = render_html(&large_fixture(10_000)).unwrap();
    let report_dir = std::path::Path::new("target/testsweeper/test-report");

    assert!(
        html.len() < 25 * 1024 * 1024,
        "10,000-test report was {} bytes; budget is 25 MiB",
        html.len()
    );
    std::fs::create_dir_all(report_dir).unwrap();
    std::fs::write(report_dir.join("index.html"), html).unwrap();

    assert!(report_dir.join("index.html").is_file());
}

fn large_fixture(test_count: usize) -> ArtifactEnvelope {
    let mut artifact = complete_fixture();
    let templates = artifact.analysis.tests.clone();
    artifact.analysis.tests = (0..test_count)
        .map(|index| {
            let mut test = templates[index % templates.len()].clone();
            if index >= templates.len() {
                test.key.name = format!("synthetic_test_{index:05}");
                test.duration_ms = 100 + index as u64 % 1_000;
                test.instrumented_duration_ms = Some(test.duration_ms * 2);
            }
            test
        })
        .collect();
    artifact
}

#[test]
fn all_renderers_atomically_write_the_offline_explorer() {
    let temp = tempdir().unwrap();

    let paths = write_all_renderers(&complete_fixture(), temp.path()).unwrap();

    assert_eq!(paths.html, temp.path().join("index.html"));
    assert_eq!(
        std::fs::read_to_string(paths.html).unwrap(),
        render_html(&complete_fixture()).unwrap()
    );
}

fn embedded_data(html: &str) -> serde_json::Value {
    serde_json::from_str(embedded_json(html)).unwrap()
}

fn embedded_json(html: &str) -> &str {
    let marker = "<script id=\"testsweeper-data\" type=\"application/json\">";
    let start = html.find(marker).unwrap() + marker.len();
    let end = html[start..].find("</script>").unwrap() + start;
    &html[start..end]
}

fn complete_fixture() -> ArtifactEnvelope {
    let mut artifact = load_json("tests/fixtures/artifact-v1.json").unwrap();
    rename_test(&mut artifact, "alpha", "parser_handles_valid_syntax");
    rename_test(&mut artifact, "beta", "renderer_handles_empty_input");
    artifact.analysis.tests[0].duration_ms = 18;
    if artifact.analysis.pareto.len() == 1 {
        let mut faster = artifact.analysis.pareto[0].clone();
        faster.selected.truncate(1);
        faster.estimated_work_ms = 12;
        faster
            .covered
            .insert(testsweeper::artifact::SignalFamilyV1::Regions, 3);
        faster
            .covered
            .insert(testsweeper::artifact::SignalFamilyV1::Branches, 2);
        artifact.analysis.pareto.insert(0, faster);
    }
    artifact
        .analysis
        .diagnostics
        .push(testsweeper::artifact::DiagnosticV1 {
            phase: testsweeper::artifact::CampaignPhaseV1::Render,
            code: "captured_output".to_owned(),
            summary: "Captured output is available separately".to_owned(),
            detail_path: Some("SECRET TEST OUTPUT".to_owned()),
            truncated: true,
        });
    artifact
}

fn rename_test(artifact: &mut ArtifactEnvelope, old: &str, new: &str) {
    for test in &mut artifact.analysis.tests {
        if test.key.name == old {
            test.key.name = new.to_owned();
        }
    }
    for portfolio in &mut artifact.analysis.portfolios {
        for key in &mut portfolio.selected {
            if key.name == old {
                key.name = new.to_owned();
            }
        }
        for item in &mut portfolio.evidence {
            if item.key.name == old {
                item.key.name = new.to_owned();
            }
            if let testsweeper::artifact::SelectionEvidenceV1::Dominated { by } = &mut item.evidence
                && by.name == old
            {
                by.name = new.to_owned();
            }
        }
    }
    for point in &mut artifact.analysis.pareto {
        for key in &mut point.selected {
            if key.name == old {
                key.name = new.to_owned();
            }
        }
    }
}
