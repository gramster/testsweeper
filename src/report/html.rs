use std::collections::{BTreeMap, BTreeSet};

use askama::Template;
use serde::Serialize;

use crate::artifact::{
    ArtifactEnvelope, CampaignPhaseV1, CampaignStatusV1, MutationSummaryV1, OutcomeV1,
    PortfolioNameV1, SelectionEvidenceV1, SignalFamilyV1, TestKeyV1,
};
use crate::report::{RenderError, Renderer};

const REPORT_CSS: &str = include_str!("assets/report.css");
const REPORT_JS: &str = include_str!("assets/report.js");

#[derive(Clone, Copy, Debug, Default)]
pub struct HtmlRenderer;

impl Renderer for HtmlRenderer {
    fn render(&self, artifact: &ArtifactEnvelope) -> Result<String, RenderError> {
        render_html(artifact)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct HtmlReportData {
    pub status: String,
    pub overview: HtmlOverview,
    pub portfolios: Vec<HtmlPortfolio>,
    pub pareto: Vec<HtmlParetoPoint>,
    pub tests: Vec<HtmlTestRow>,
    pub coverage: Vec<HtmlCoverageRow>,
    pub runs: Vec<HtmlRunRow>,
    pub diagnostics: Vec<HtmlDiagnostic>,
    /// Present only once `testsweeper mutate` has run for this campaign,
    /// mirroring `AnalysisArtifactV1::mutation_summary`. `None` (serialized
    /// as JSON `null`) for every campaign that only ever ran `analyze`, so
    /// `report.js` renders nothing extra and the report is unaffected.
    pub mutation_summary: Option<HtmlMutationSummary>,
}

#[derive(Clone, Debug, Serialize)]
pub struct HtmlMutationSummary {
    pub generated: u64,
    pub tested: u64,
    pub dropped_by_budget: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct HtmlOverview {
    pub campaign_id: String,
    pub fingerprint: String,
    pub total_tests: usize,
    pub passing_tests: usize,
    pub full_work_ms: u64,
    pub baseline_wall_time_ms: Option<u64>,
    pub exact_tests: usize,
    pub exact_work_ms: u64,
    pub exact_wall_time_ms: Option<u64>,
    pub exact_verified: bool,
    pub signal_elements: usize,
    pub diagnostic_count: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct HtmlPortfolio {
    pub name: String,
    pub label: String,
    pub selected_count: usize,
    pub estimated_work_ms: u64,
    pub verified: bool,
    pub manifest: String,
    pub coverage: Vec<HtmlFamilyCoverage>,
    pub selected: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct HtmlFamilyCoverage {
    pub family: String,
    pub covered: u64,
    pub observable: u64,
    pub percent: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct HtmlParetoPoint {
    pub selected_count: usize,
    pub estimated_work_ms: u64,
    pub coverage_percent: f64,
    pub coverage: Vec<HtmlFamilyCoverage>,
}

#[derive(Clone, Debug, Serialize)]
pub struct HtmlTestRow {
    pub id: String,
    pub package: String,
    pub target: String,
    pub name: String,
    pub outcome: String,
    pub duration_ms: u64,
    pub instrumented_duration_ms: Option<u64>,
    pub unique_contribution: u64,
    pub memberships: Vec<String>,
    pub dominated_by: Option<String>,
    pub stability: String,
    pub evidence: Vec<String>,
    /// Mutation-kill quality as a 0-100 percentage, mirroring how
    /// `HtmlFamilyCoverage::percent` is precomputed for display rather than
    /// left as a raw fraction. `None` (JSON `null`) for every test on any
    /// campaign that has never run `mutate` (or for a test `mutate` never
    /// scored) -- same "additive, absent by default" shape as the
    /// underlying `TestObservationV1::mutation_quality` it is derived from.
    pub mutation_quality: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct HtmlCoverageRow {
    pub family: String,
    pub file: String,
    pub elements: u64,
    pub unique_elements: u64,
    pub redundant_elements: u64,
    pub unprovided_elements: u64,
    pub max_providers: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct HtmlRunRow {
    pub label: String,
    pub value: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct HtmlDiagnostic {
    pub phase: String,
    pub code: String,
    pub summary: String,
    pub truncated: bool,
}

impl HtmlReportData {
    pub fn from_artifact(artifact: &ArtifactEnvelope) -> Self {
        let analysis = &artifact.analysis;
        let provider_counts = provider_counts(artifact);
        let exact = analysis
            .portfolios
            .iter()
            .find(|portfolio| portfolio.name == PortfolioNameV1::Exact);
        let exact_verified = analysis.campaign.status == CampaignStatusV1::Complete
            && exact.map(|portfolio| portfolio.verified).unwrap_or(false)
            && analysis
                .validation
                .as_ref()
                .map(|validation| validation.verified)
                .unwrap_or(false);

        let mut memberships: BTreeMap<TestKeyV1, Vec<String>> = BTreeMap::new();
        let mut evidence: BTreeMap<TestKeyV1, Vec<String>> = BTreeMap::new();
        let mut dominated_by: BTreeMap<TestKeyV1, String> = BTreeMap::new();
        let mut instability: BTreeMap<TestKeyV1, u32> = BTreeMap::new();
        for portfolio in &analysis.portfolios {
            let label = portfolio_label(portfolio.name).to_owned();
            for key in &portfolio.selected {
                memberships
                    .entry(key.clone())
                    .or_default()
                    .push(label.clone());
            }
            for item in &portfolio.evidence {
                match &item.evidence {
                    SelectionEvidenceV1::Dominated { by } => {
                        dominated_by.insert(item.key.clone(), test_label(by));
                    }
                    SelectionEvidenceV1::Unstable { samples } => {
                        instability.insert(item.key.clone(), *samples);
                    }
                    _ => {}
                }
                evidence
                    .entry(item.key.clone())
                    .or_default()
                    .push(format!("{label}: {}", evidence_label(&item.evidence)));
            }
        }

        Self {
            status: status_label(analysis.campaign.status).to_owned(),
            overview: HtmlOverview {
                campaign_id: analysis.campaign.id.clone(),
                fingerprint: analysis.campaign.fingerprint.clone(),
                total_tests: analysis.tests.len(),
                passing_tests: analysis
                    .tests
                    .iter()
                    .filter(|test| test.outcome == OutcomeV1::Passed)
                    .count(),
                full_work_ms: analysis.tests.iter().map(|test| test.duration_ms).sum(),
                baseline_wall_time_ms: analysis.baseline_wall_time_ms,
                exact_tests: exact.map(|portfolio| portfolio.selected.len()).unwrap_or(0),
                exact_work_ms: exact
                    .map(|portfolio| portfolio.estimated_work_ms)
                    .unwrap_or(0),
                exact_wall_time_ms: analysis
                    .validation
                    .as_ref()
                    .filter(|validation| validation.verified)
                    .map(|validation| validation.observed_wall_time_ms),
                exact_verified,
                signal_elements: analysis.signal_elements.len(),
                diagnostic_count: analysis.diagnostics.len(),
            },
            portfolios: analysis
                .portfolios
                .iter()
                .map(|portfolio| HtmlPortfolio {
                    name: portfolio_name(portfolio.name).to_owned(),
                    label: portfolio_label(portfolio.name).to_owned(),
                    selected_count: portfolio.selected.len(),
                    estimated_work_ms: portfolio.estimated_work_ms,
                    verified: portfolio.name == PortfolioNameV1::Exact && exact_verified,
                    manifest: format!("portfolio-{}.json", portfolio_name(portfolio.name)),
                    coverage: family_coverage(&portfolio.covered, &portfolio.observable),
                    selected: portfolio.selected.iter().map(test_label).collect(),
                })
                .collect(),
            pareto: analysis
                .pareto
                .iter()
                .map(|point| {
                    let coverage = family_coverage(&point.covered, &point.observable);
                    let coverage_percent = coverage
                        .iter()
                        .map(|family| family.percent)
                        .reduce(f64::min)
                        .unwrap_or(0.0);
                    HtmlParetoPoint {
                        selected_count: point.selected.len(),
                        estimated_work_ms: point.estimated_work_ms,
                        coverage_percent,
                        coverage,
                    }
                })
                .collect(),
            tests: analysis
                .tests
                .iter()
                .map(|test| HtmlTestRow {
                    id: test_label(&test.key),
                    package: test.key.package_id.clone(),
                    target: format!("{} / {}", test.key.target_kind, test.key.target_name),
                    name: test.key.name.clone(),
                    outcome: outcome_label(test.outcome).to_owned(),
                    duration_ms: test.duration_ms,
                    instrumented_duration_ms: test.instrumented_duration_ms,
                    unique_contribution: test
                        .signals
                        .iter()
                        .map(|(family, bitmap)| {
                            bitmap
                                .to_bitmap()
                                .ok()
                                .into_iter()
                                .flatten()
                                .filter(|element| {
                                    provider_counts
                                        .get(&(*family, *element))
                                        .copied()
                                        .unwrap_or(0)
                                        == 1
                                })
                                .count() as u64
                        })
                        .sum(),
                    memberships: memberships.get(&test.key).cloned().unwrap_or_default(),
                    dominated_by: dominated_by.get(&test.key).cloned(),
                    stability: instability.get(&test.key).map_or_else(
                        || "stable".to_owned(),
                        |samples| format!("unstable across {samples} samples"),
                    ),
                    evidence: evidence.get(&test.key).cloned().unwrap_or_default(),
                    mutation_quality: test.mutation_quality.map(|quality| quality * 100.0),
                })
                .collect(),
            coverage: coverage_rows(artifact, &provider_counts),
            runs: run_rows(artifact, exact_verified),
            diagnostics: analysis
                .diagnostics
                .iter()
                .map(|diagnostic| HtmlDiagnostic {
                    phase: phase_label(diagnostic.phase).to_owned(),
                    code: diagnostic.code.clone(),
                    summary: diagnostic.summary.clone(),
                    truncated: diagnostic.truncated,
                })
                .collect(),
            mutation_summary: analysis.mutation_summary.map(html_mutation_summary),
        }
    }
}

fn html_mutation_summary(summary: MutationSummaryV1) -> HtmlMutationSummary {
    HtmlMutationSummary {
        generated: summary.generated,
        tested: summary.tested,
        dropped_by_budget: summary.dropped_by_budget,
    }
}

#[derive(Template)]
#[template(path = "report.html")]
struct ReportTemplate<'a> {
    css: &'a str,
    js: &'a str,
    embedded_json: &'a str,
}

pub fn render_html(artifact: &ArtifactEnvelope) -> Result<String, RenderError> {
    let data = HtmlReportData::from_artifact(artifact);
    let json = serde_json::to_string(&data)?;
    let embedded_json = escape_embedded_json(&json);
    Ok(ReportTemplate {
        css: REPORT_CSS,
        js: REPORT_JS,
        embedded_json: &embedded_json,
    }
    .render()?)
}

fn provider_counts(artifact: &ArtifactEnvelope) -> BTreeMap<(SignalFamilyV1, u32), u64> {
    let mut providers = BTreeMap::new();
    for test in &artifact.analysis.tests {
        for (family, bitmap) in &test.signals {
            if let Ok(elements) = bitmap.to_bitmap() {
                for element in elements {
                    *providers.entry((*family, element)).or_default() += 1;
                }
            }
        }
    }
    providers
}

fn coverage_rows(
    artifact: &ArtifactEnvelope,
    providers: &BTreeMap<(SignalFamilyV1, u32), u64>,
) -> Vec<HtmlCoverageRow> {
    #[derive(Default)]
    struct Counts {
        elements: u64,
        unique: u64,
        redundant: u64,
        unprovided: u64,
        max_providers: u64,
    }

    let mut grouped: BTreeMap<(SignalFamilyV1, String), Counts> = BTreeMap::new();
    for element in &artifact.analysis.signal_elements {
        let file = element
            .display
            .get("file")
            .cloned()
            .unwrap_or_else(|| source_file(&element.canonical_key));
        let counts = grouped.entry((element.family, file)).or_default();
        let provider_count = providers
            .get(&(element.family, element.element_id))
            .copied()
            .unwrap_or(0);
        counts.elements += 1;
        counts.max_providers = counts.max_providers.max(provider_count);
        match provider_count {
            0 => counts.unprovided += 1,
            1 => counts.unique += 1,
            _ => counts.redundant += 1,
        }
    }

    grouped
        .into_iter()
        .map(|((family, file), counts)| HtmlCoverageRow {
            family: family_label(family).to_owned(),
            file,
            elements: counts.elements,
            unique_elements: counts.unique,
            redundant_elements: counts.redundant,
            unprovided_elements: counts.unprovided,
            max_providers: counts.max_providers,
        })
        .collect()
}

fn run_rows(artifact: &ArtifactEnvelope, exact_verified: bool) -> Vec<HtmlRunRow> {
    let campaign = &artifact.analysis.campaign;
    let mut rows = vec![
        run_row("Campaign ID", &campaign.id),
        run_row("Fingerprint", &campaign.fingerprint),
        run_row("Phase", phase_label(campaign.phase)),
        run_row("Status", status_label(campaign.status)),
        run_row(
            "Exact validation",
            if exact_verified {
                "verified"
            } else {
                "unverified"
            },
        ),
    ];
    if let Some(validation) = &artifact.analysis.validation {
        if validation.verified {
            rows.push(run_row(
                "Observed Exact wall time",
                &format!("{} ms", validation.observed_wall_time_ms),
            ));
        } else {
            rows.push(run_row(
                "Observed Exact wall time",
                "not measured (validation failed)",
            ));
        }
    }
    if let Some(baseline_wall_time_ms) = artifact.analysis.baseline_wall_time_ms {
        rows.push(run_row(
            "Observed baseline wall time",
            &format!("{baseline_wall_time_ms} ms"),
        ));
    }
    rows
}

fn run_row(label: &str, value: &str) -> HtmlRunRow {
    HtmlRunRow {
        label: label.to_owned(),
        value: value.to_owned(),
    }
}

fn family_coverage(
    covered: &BTreeMap<SignalFamilyV1, u64>,
    observable: &BTreeMap<SignalFamilyV1, u64>,
) -> Vec<HtmlFamilyCoverage> {
    let families = covered
        .keys()
        .chain(observable.keys())
        .copied()
        .collect::<BTreeSet<_>>();
    families
        .into_iter()
        .map(|family| {
            let covered = covered.get(&family).copied().unwrap_or(0);
            let observable = observable.get(&family).copied().unwrap_or(0);
            HtmlFamilyCoverage {
                family: family_label(family).to_owned(),
                covered,
                observable,
                percent: percent(covered, observable),
            }
        })
        .collect()
}

fn percent(covered: u64, observable: u64) -> f64 {
    if observable == 0 {
        0.0
    } else {
        covered as f64 * 100.0 / observable as f64
    }
}

fn evidence_label(evidence: &SelectionEvidenceV1) -> String {
    match evidence {
        SelectionEvidenceV1::Mandatory {
            family,
            element_count,
        } => format!(
            "mandatory; uniquely covers {element_count} {} elements",
            family_label(*family)
        ),
        SelectionEvidenceV1::Marginal {
            new_elements,
            cost_ms,
        } => {
            let contribution = new_elements
                .iter()
                .map(|(family, count)| format!("{count} {}", family_label(*family)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("marginal; added {contribution} in {cost_ms} ms")
        }
        SelectionEvidenceV1::Complete => "complete; no remaining contribution".to_owned(),
        SelectionEvidenceV1::Dominated { by } => {
            format!("dominated by {}", test_label(by))
        }
        SelectionEvidenceV1::Ineligible { outcome } => {
            format!("ineligible; outcome was {}", outcome_label(*outcome))
        }
        SelectionEvidenceV1::Unstable { samples } => {
            format!("unstable across {samples} samples")
        }
    }
}

fn test_label(key: &TestKeyV1) -> String {
    format!(
        "{} :: {} :: {} :: {}",
        key.package_id, key.target_name, key.binary_id, key.name
    )
}

fn source_file(canonical_key: &str) -> String {
    canonical_key
        .split_once(':')
        .map(|(file, _)| file)
        .unwrap_or(canonical_key)
        .to_owned()
}

fn status_label(status: CampaignStatusV1) -> &'static str {
    match status {
        CampaignStatusV1::InProgress => "in_progress",
        CampaignStatusV1::Complete => "complete",
        CampaignStatusV1::Incomplete => "incomplete",
    }
}

fn phase_label(phase: CampaignPhaseV1) -> &'static str {
    match phase {
        CampaignPhaseV1::Doctor => "doctor",
        CampaignPhaseV1::Discover => "discover",
        CampaignPhaseV1::Baseline => "baseline",
        CampaignPhaseV1::Instrument => "instrument",
        CampaignPhaseV1::Observe => "observe",
        CampaignPhaseV1::Optimize => "optimize",
        CampaignPhaseV1::Validate => "validate",
        CampaignPhaseV1::Render => "render",
    }
}

fn portfolio_name(name: PortfolioNameV1) -> &'static str {
    match name {
        PortfolioNameV1::Exact => "exact",
        PortfolioNameV1::P99 => "p99",
        PortfolioNameV1::P95 => "p95",
        PortfolioNameV1::P90 => "p90",
    }
}

fn portfolio_label(name: PortfolioNameV1) -> &'static str {
    match name {
        PortfolioNameV1::Exact => "Exact",
        PortfolioNameV1::P99 => "99%",
        PortfolioNameV1::P95 => "95%",
        PortfolioNameV1::P90 => "90%",
    }
}

fn family_label(family: SignalFamilyV1) -> &'static str {
    match family {
        SignalFamilyV1::Regions => "regions",
        SignalFamilyV1::Branches => "branches",
    }
}

fn outcome_label(outcome: OutcomeV1) -> &'static str {
    match outcome {
        OutcomeV1::Passed => "passed",
        OutcomeV1::Failed => "failed",
        OutcomeV1::TimedOut => "timed_out",
        OutcomeV1::Skipped => "skipped",
        OutcomeV1::Interrupted => "interrupted",
    }
}

fn escape_embedded_json(value: &str) -> String {
    value
        .replace('&', "\\u0026")
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}
