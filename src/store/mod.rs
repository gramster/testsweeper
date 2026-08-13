mod fingerprint;
mod sqlite;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io;
use thiserror::Error;

use crate::model::{
    Campaign, CampaignFingerprint, CampaignId, CampaignPhase, CampaignStatus, Outcome, SignalFamily,
};

pub use fingerprint::{FingerprintInput, FingerprintSet, compute_fingerprints};
pub use sqlite::Store;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EnvironmentKey {
    pub os: String,
    pub architecture: String,
    pub target_triple: String,
    pub cargo_profile: String,
    pub cpu_count: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RefreshMode {
    Reuse,
    Refresh,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HistorySample {
    pub semantic_fingerprint: String,
    pub outcome: Outcome,
    pub duration_ms: u64,
    pub observed_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CampaignSeed {
    pub fingerprint: CampaignFingerprint,
    pub semantic_fingerprint: String,
    pub environment: EnvironmentKey,
    pub metadata: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredSignalElement {
    pub family: SignalFamily,
    pub element_id: u32,
    pub canonical_key: String,
    pub display: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MutantRecord {
    pub mutant_id: String,
    pub file: String,
    pub span: crate::rust::SourceSpan,
    pub genre: String,
    pub diff: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MutantOutcome {
    Killed,
    Survived,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StoredCampaign {
    pub campaign: Campaign,
    pub semantic_fingerprint: String,
    pub environment: EnvironmentKey,
    pub metadata: Value,
    pub signal_elements: Vec<StoredSignalElement>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("store sqlite operation failed: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("store JSON serialization failed: {0}")]
    Json(#[from] serde_json::Error),
    #[error("store I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("campaign {0:?} was not found")]
    CampaignNotFound(CampaignId),
    #[error("store fingerprint input is invalid: {0}")]
    InvalidFingerprintInput(String),
    #[error("store integer value {0} does not fit in target type")]
    IntegerOutOfRange(i64),
    #[error("store integer value {0} is negative")]
    NegativeInteger(i64),
    #[error("store timestamp generation failed")]
    Clock,
    #[error("store path {0} has no file name")]
    MissingFileName(String),
    #[error("store path {0} is outside the workspace root")]
    PathOutsideWorkspace(String),
}

pub type StoreResult<T> = Result<T, StoreError>;

pub(crate) fn campaign_phase_to_str(phase: CampaignPhase) -> &'static str {
    match phase {
        CampaignPhase::Doctor => "doctor",
        CampaignPhase::Discover => "discover",
        CampaignPhase::Baseline => "baseline",
        CampaignPhase::Instrument => "instrument",
        CampaignPhase::Observe => "observe",
        CampaignPhase::Optimize => "optimize",
        CampaignPhase::Validate => "validate",
        CampaignPhase::Render => "render",
    }
}

pub(crate) fn campaign_phase_from_str(value: &str) -> StoreResult<CampaignPhase> {
    match value {
        "doctor" => Ok(CampaignPhase::Doctor),
        "discover" => Ok(CampaignPhase::Discover),
        "baseline" => Ok(CampaignPhase::Baseline),
        "instrument" => Ok(CampaignPhase::Instrument),
        "observe" => Ok(CampaignPhase::Observe),
        "optimize" => Ok(CampaignPhase::Optimize),
        "validate" => Ok(CampaignPhase::Validate),
        "render" => Ok(CampaignPhase::Render),
        _ => Err(StoreError::InvalidFingerprintInput(format!(
            "unknown campaign phase {value:?}"
        ))),
    }
}

pub(crate) fn campaign_status_to_str(status: CampaignStatus) -> &'static str {
    match status {
        CampaignStatus::InProgress => "in_progress",
        CampaignStatus::Complete => "complete",
        CampaignStatus::Incomplete => "incomplete",
    }
}

pub(crate) fn campaign_status_from_str(value: &str) -> StoreResult<CampaignStatus> {
    match value {
        "in_progress" => Ok(CampaignStatus::InProgress),
        "complete" => Ok(CampaignStatus::Complete),
        "incomplete" => Ok(CampaignStatus::Incomplete),
        _ => Err(StoreError::InvalidFingerprintInput(format!(
            "unknown campaign status {value:?}"
        ))),
    }
}

pub(crate) fn outcome_to_str(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Passed => "passed",
        Outcome::Failed => "failed",
        Outcome::TimedOut => "timed_out",
        Outcome::Skipped => "skipped",
        Outcome::Interrupted => "interrupted",
    }
}

pub(crate) fn outcome_from_str(value: &str) -> StoreResult<Outcome> {
    match value {
        "passed" => Ok(Outcome::Passed),
        "failed" => Ok(Outcome::Failed),
        "timed_out" => Ok(Outcome::TimedOut),
        "skipped" => Ok(Outcome::Skipped),
        "interrupted" => Ok(Outcome::Interrupted),
        _ => Err(StoreError::InvalidFingerprintInput(format!(
            "unknown outcome {value:?}"
        ))),
    }
}

pub(crate) fn mutant_outcome_to_str(outcome: MutantOutcome) -> &'static str {
    match outcome {
        MutantOutcome::Killed => "killed",
        MutantOutcome::Survived => "survived",
    }
}

pub(crate) fn mutant_outcome_from_str(value: &str) -> StoreResult<MutantOutcome> {
    match value {
        "killed" => Ok(MutantOutcome::Killed),
        "survived" => Ok(MutantOutcome::Survived),
        _ => Err(StoreError::InvalidFingerprintInput(format!(
            "unknown mutant outcome {value:?}"
        ))),
    }
}
