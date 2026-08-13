mod html;
mod terminal;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

use crate::artifact::{ArtifactEnvelope, PortfolioNameV1, TestKeyV1};

pub use html::{HtmlRenderer, HtmlReportData, render_html};
pub use terminal::{TerminalRenderer, render_terminal};

pub trait Renderer {
    fn render(&self, artifact: &ArtifactEnvelope) -> Result<String, RenderError>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RenderedPaths {
    pub terminal_summary: PathBuf,
    pub html: PathBuf,
    pub portfolio_manifests: BTreeMap<PortfolioNameV1, PathBuf>,
    pub terminal_text: String,
}

#[derive(Debug, Error)]
pub enum RenderError {
    #[error("report template rendering failed: {0}")]
    Template(#[from] askama::Error),
    #[error("report rendering failed: {0}")]
    Format(#[from] std::fmt::Error),
    #[error("report JSON serialization failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("report I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Serialize)]
struct PortfolioManifestV1<'a> {
    schema_major: u16,
    campaign_id: &'a str,
    campaign_fingerprint: &'a str,
    portfolio_name: PortfolioNameV1,
    validation_status: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    fingerprint_inputs: Option<&'a Value>,
    tests: Vec<TestKeyV1>,
    all_observed_tests: Vec<TestKeyV1>,
}

pub fn write_all_renderers(
    artifact: &ArtifactEnvelope,
    work_dir: impl AsRef<Path>,
) -> Result<RenderedPaths, RenderError> {
    write_all_renderers_with_fingerprint_inputs(artifact, work_dir, None)
}

pub fn write_all_renderers_with_fingerprint_inputs(
    artifact: &ArtifactEnvelope,
    work_dir: impl AsRef<Path>,
    fingerprint_inputs: Option<&Value>,
) -> Result<RenderedPaths, RenderError> {
    let work_dir = work_dir.as_ref();
    fs::create_dir_all(work_dir)?;

    let terminal_text = render_terminal(artifact, false)?;
    let html_text = render_html(artifact)?;
    let terminal_summary = work_dir.join("terminal-summary.txt");
    write_atomic(&terminal_summary, terminal_text.as_bytes())?;
    let portfolio_manifests =
        write_portfolio_manifests_with_fingerprint_inputs(artifact, work_dir, fingerprint_inputs)?;
    let html = work_dir.join("index.html");
    write_atomic(&html, html_text.as_bytes())?;

    Ok(RenderedPaths {
        terminal_summary,
        html,
        portfolio_manifests,
        terminal_text,
    })
}

pub fn write_portfolio_manifests(
    artifact: &ArtifactEnvelope,
    work_dir: impl AsRef<Path>,
) -> Result<BTreeMap<PortfolioNameV1, PathBuf>, RenderError> {
    write_portfolio_manifests_with_fingerprint_inputs(artifact, work_dir, None)
}

pub fn write_portfolio_manifests_with_fingerprint_inputs(
    artifact: &ArtifactEnvelope,
    work_dir: impl AsRef<Path>,
    fingerprint_inputs: Option<&Value>,
) -> Result<BTreeMap<PortfolioNameV1, PathBuf>, RenderError> {
    let work_dir = work_dir.as_ref();
    fs::create_dir_all(work_dir)?;

    let validation_status = validation_status(artifact);
    let exact_manifest_path = work_dir.join("portfolio-exact.json");
    if validation_status != "verified" && exact_manifest_path.exists() {
        fs::remove_file(&exact_manifest_path)?;
    }
    let mut all_observed_tests: Vec<TestKeyV1> = artifact
        .analysis
        .tests
        .iter()
        .map(|test| test.key.clone())
        .collect();
    all_observed_tests.sort();

    let mut written = BTreeMap::new();
    for portfolio in &artifact.analysis.portfolios {
        if portfolio.name == PortfolioNameV1::Exact && validation_status != "verified" {
            continue;
        }
        let mut tests = portfolio.selected.clone();
        tests.sort();
        let manifest = PortfolioManifestV1 {
            schema_major: artifact.schema_major,
            campaign_id: &artifact.analysis.campaign.id,
            campaign_fingerprint: &artifact.analysis.campaign.fingerprint,
            portfolio_name: portfolio.name,
            validation_status,
            fingerprint_inputs,
            tests,
            all_observed_tests: all_observed_tests.clone(),
        };
        let path = work_dir.join(format!(
            "portfolio-{}.json",
            portfolio_name_str(portfolio.name)
        ));
        let mut bytes = serde_json::to_vec_pretty(&manifest)?;
        bytes.push(b'\n');
        write_atomic(&path, &bytes)?;
        written.insert(portfolio.name, path);
    }
    Ok(written)
}

fn validation_status(artifact: &ArtifactEnvelope) -> &'static str {
    if artifact.analysis.campaign.status != crate::artifact::CampaignStatusV1::Complete {
        return "incomplete";
    }

    match artifact
        .analysis
        .validation
        .as_ref()
        .map(|validation| validation.verified)
    {
        Some(true) => "verified",
        Some(false) => "validation_failed",
        None => "unverified",
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RenderError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("report");
    let temp_path = path.with_file_name(format!(".{filename}.{}.tmp", Uuid::now_v7().simple()));
    fs::write(&temp_path, bytes)?;
    fs::rename(&temp_path, path)?;
    Ok(())
}

fn portfolio_name_str(name: PortfolioNameV1) -> &'static str {
    match name {
        PortfolioNameV1::Exact => "exact",
        PortfolioNameV1::P99 => "p99",
        PortfolioNameV1::P95 => "p95",
        PortfolioNameV1::P90 => "p90",
    }
}
