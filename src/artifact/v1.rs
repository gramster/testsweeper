use base64::{Engine as _, engine::general_purpose::STANDARD};
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::Cursor;

use crate::artifact::ArtifactError;
use crate::model::{
    BuildPlatform, Campaign, CampaignPhase, CampaignStatus, Outcome, ParetoPoint, Portfolio,
    PortfolioEvidence, PortfolioName, SelectionEvidence, SignalFamily, TestKey, TestObservation,
};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildPlatformV1 {
    Host,
    Target,
}

impl From<BuildPlatform> for BuildPlatformV1 {
    fn from(platform: BuildPlatform) -> Self {
        match platform {
            BuildPlatform::Host => Self::Host,
            BuildPlatform::Target => Self::Target,
        }
    }
}

impl From<BuildPlatformV1> for BuildPlatform {
    fn from(platform: BuildPlatformV1) -> Self {
        match platform {
            BuildPlatformV1::Host => Self::Host,
            BuildPlatformV1::Target => Self::Target,
        }
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct TestKeyV1 {
    pub package_id: String,
    pub target_kind: String,
    pub target_name: String,
    pub binary_id: String,
    pub name: String,
    pub build_platform: BuildPlatformV1,
}

impl From<&TestKey> for TestKeyV1 {
    fn from(key: &TestKey) -> Self {
        Self {
            package_id: key.package_id.clone(),
            target_kind: key.target_kind.clone(),
            target_name: key.target_name.clone(),
            binary_id: key.binary_id.clone(),
            name: key.name.clone(),
            build_platform: key.build_platform.into(),
        }
    }
}

impl From<TestKeyV1> for TestKey {
    fn from(key: TestKeyV1) -> Self {
        Self {
            package_id: key.package_id,
            target_kind: key.target_kind,
            target_name: key.target_name,
            binary_id: key.binary_id,
            name: key.name,
            build_platform: key.build_platform.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeV1 {
    Passed,
    Failed,
    TimedOut,
    Skipped,
    Interrupted,
}

impl From<Outcome> for OutcomeV1 {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Passed => Self::Passed,
            Outcome::Failed => Self::Failed,
            Outcome::TimedOut => Self::TimedOut,
            Outcome::Skipped => Self::Skipped,
            Outcome::Interrupted => Self::Interrupted,
        }
    }
}

impl From<OutcomeV1> for Outcome {
    fn from(outcome: OutcomeV1) -> Self {
        match outcome {
            OutcomeV1::Passed => Self::Passed,
            OutcomeV1::Failed => Self::Failed,
            OutcomeV1::TimedOut => Self::TimedOut,
            OutcomeV1::Skipped => Self::Skipped,
            OutcomeV1::Interrupted => Self::Interrupted,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalFamilyV1 {
    Regions,
    Branches,
}

impl From<SignalFamily> for SignalFamilyV1 {
    fn from(family: SignalFamily) -> Self {
        match family {
            SignalFamily::Regions => Self::Regions,
            SignalFamily::Branches => Self::Branches,
        }
    }
}

impl From<SignalFamilyV1> for SignalFamily {
    fn from(family: SignalFamilyV1) -> Self {
        match family {
            SignalFamilyV1::Regions => Self::Regions,
            SignalFamilyV1::Branches => Self::Branches,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignPhaseV1 {
    Doctor,
    Discover,
    Baseline,
    Instrument,
    Observe,
    Optimize,
    Validate,
    Render,
}

impl From<CampaignPhase> for CampaignPhaseV1 {
    fn from(phase: CampaignPhase) -> Self {
        match phase {
            CampaignPhase::Doctor => Self::Doctor,
            CampaignPhase::Discover => Self::Discover,
            CampaignPhase::Baseline => Self::Baseline,
            CampaignPhase::Instrument => Self::Instrument,
            CampaignPhase::Observe => Self::Observe,
            CampaignPhase::Optimize => Self::Optimize,
            CampaignPhase::Validate => Self::Validate,
            CampaignPhase::Render => Self::Render,
        }
    }
}

impl From<CampaignPhaseV1> for CampaignPhase {
    fn from(phase: CampaignPhaseV1) -> Self {
        match phase {
            CampaignPhaseV1::Doctor => Self::Doctor,
            CampaignPhaseV1::Discover => Self::Discover,
            CampaignPhaseV1::Baseline => Self::Baseline,
            CampaignPhaseV1::Instrument => Self::Instrument,
            CampaignPhaseV1::Observe => Self::Observe,
            CampaignPhaseV1::Optimize => Self::Optimize,
            CampaignPhaseV1::Validate => Self::Validate,
            CampaignPhaseV1::Render => Self::Render,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignStatusV1 {
    InProgress,
    Complete,
    Incomplete,
}

impl From<CampaignStatus> for CampaignStatusV1 {
    fn from(status: CampaignStatus) -> Self {
        match status {
            CampaignStatus::InProgress => Self::InProgress,
            CampaignStatus::Complete => Self::Complete,
            CampaignStatus::Incomplete => Self::Incomplete,
        }
    }
}

impl From<CampaignStatusV1> for CampaignStatus {
    fn from(status: CampaignStatusV1) -> Self {
        match status {
            CampaignStatusV1::InProgress => Self::InProgress,
            CampaignStatusV1::Complete => Self::Complete,
            CampaignStatusV1::Incomplete => Self::Incomplete,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortfolioNameV1 {
    Exact,
    P99,
    P95,
    P90,
}

impl From<PortfolioName> for PortfolioNameV1 {
    fn from(name: PortfolioName) -> Self {
        match name {
            PortfolioName::Exact => Self::Exact,
            PortfolioName::P99 => Self::P99,
            PortfolioName::P95 => Self::P95,
            PortfolioName::P90 => Self::P90,
        }
    }
}

impl From<PortfolioNameV1> for PortfolioName {
    fn from(name: PortfolioNameV1) -> Self {
        match name {
            PortfolioNameV1::Exact => Self::Exact,
            PortfolioNameV1::P99 => Self::P99,
            PortfolioNameV1::P95 => Self::P95,
            PortfolioNameV1::P90 => Self::P90,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SelectionEvidenceV1 {
    Mandatory {
        family: SignalFamilyV1,
        element_count: u64,
    },
    Marginal {
        new_elements: BTreeMap<SignalFamilyV1, u64>,
        cost_ms: u64,
    },
    Complete,
    Dominated {
        by: TestKeyV1,
    },
    Ineligible {
        outcome: OutcomeV1,
    },
    Unstable {
        samples: u32,
    },
}

impl From<&SelectionEvidence> for SelectionEvidenceV1 {
    fn from(evidence: &SelectionEvidence) -> Self {
        match evidence {
            SelectionEvidence::Mandatory {
                family,
                element_count,
            } => Self::Mandatory {
                family: (*family).into(),
                element_count: *element_count,
            },
            SelectionEvidence::Marginal {
                new_elements,
                cost_ms,
            } => Self::Marginal {
                new_elements: signal_counts_to_v1(new_elements),
                cost_ms: *cost_ms,
            },
            SelectionEvidence::Complete => Self::Complete,
            SelectionEvidence::Dominated { by } => Self::Dominated { by: by.into() },
            SelectionEvidence::Ineligible { outcome } => Self::Ineligible {
                outcome: (*outcome).into(),
            },
            SelectionEvidence::Unstable { samples } => Self::Unstable { samples: *samples },
        }
    }
}

impl From<SelectionEvidenceV1> for SelectionEvidence {
    fn from(evidence: SelectionEvidenceV1) -> Self {
        match evidence {
            SelectionEvidenceV1::Mandatory {
                family,
                element_count,
            } => Self::Mandatory {
                family: family.into(),
                element_count,
            },
            SelectionEvidenceV1::Marginal {
                new_elements,
                cost_ms,
            } => Self::Marginal {
                new_elements: signal_counts_from_v1(new_elements),
                cost_ms,
            },
            SelectionEvidenceV1::Complete => Self::Complete,
            SelectionEvidenceV1::Dominated { by } => Self::Dominated { by: by.into() },
            SelectionEvidenceV1::Ineligible { outcome } => Self::Ineligible {
                outcome: outcome.into(),
            },
            SelectionEvidenceV1::Unstable { samples } => Self::Unstable { samples },
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CampaignV1 {
    pub id: String,
    pub fingerprint: String,
    pub phase: CampaignPhaseV1,
    pub status: CampaignStatusV1,
}

impl From<&Campaign> for CampaignV1 {
    fn from(campaign: &Campaign) -> Self {
        Self {
            id: campaign.id.0.clone(),
            fingerprint: campaign.fingerprint.0.clone(),
            phase: campaign.phase.into(),
            status: campaign.status.into(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BitmapV1 {
    pub encoding: String,
    pub data: String,
}

impl BitmapV1 {
    pub const ROARING_BASE64: &str = "roaring-base64";

    pub fn from_bitmap(bitmap: &RoaringBitmap) -> Result<Self, ArtifactError> {
        let mut bytes = Vec::new();
        bitmap
            .serialize_into(&mut bytes)
            .map_err(ArtifactError::Bitmap)?;

        Ok(Self {
            encoding: Self::ROARING_BASE64.to_owned(),
            data: STANDARD.encode(bytes),
        })
    }

    pub fn to_bitmap(&self) -> Result<RoaringBitmap, ArtifactError> {
        if self.encoding != Self::ROARING_BASE64 {
            return Err(ArtifactError::UnsupportedBitmapEncoding(
                self.encoding.clone(),
            ));
        }

        let bytes = STANDARD.decode(&self.data)?;
        RoaringBitmap::deserialize_from(&mut Cursor::new(bytes)).map_err(ArtifactError::Bitmap)
    }
}

// `Eq` is deliberately not derived here (unlike most other artifact V1
// types): `mutation_quality` is an `Option<f64>`, and `f64` has no `Eq`
// impl. `optimize::exact::OptimizationTest` -- this codebase's other struct
// carrying a `mutation_quality: Option<f64>` field -- follows the same
// PartialEq-only precedent.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TestObservationV1 {
    pub key: TestKeyV1,
    pub outcome: OutcomeV1,
    pub duration_ms: u64,
    pub instrumented_duration_ms: Option<u64>,
    pub signals: BTreeMap<SignalFamilyV1, BitmapV1>,
    /// Mutation-kill quality (kills / applicable mutants) from a prior
    /// `mutate` run, if one has been run for this campaign. `None` for
    /// every test on any campaign that has never run `mutate` (or for a
    /// test `mutate` never scored), so old stored artifacts without this
    /// field deserialize with it absent, exactly like this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutation_quality: Option<f64>,
}

impl TestObservationV1 {
    pub fn try_into_model(self) -> Result<TestObservation, ArtifactError> {
        Ok(TestObservation {
            key: self.key.into(),
            outcome: self.outcome.into(),
            duration_ms: self.duration_ms,
            instrumented_duration_ms: self.instrumented_duration_ms,
            signals: self
                .signals
                .into_iter()
                .map(|(family, bitmap)| {
                    Ok((
                        family.into(),
                        bitmap.to_bitmap()?.into_iter().collect::<Vec<_>>(),
                    ))
                })
                .collect::<Result<_, ArtifactError>>()?,
        })
    }
}

impl TryFrom<&TestObservation> for TestObservationV1 {
    type Error = ArtifactError;

    fn try_from(observation: &TestObservation) -> Result<Self, Self::Error> {
        Ok(Self {
            key: (&observation.key).into(),
            outcome: observation.outcome.into(),
            duration_ms: observation.duration_ms,
            instrumented_duration_ms: observation.instrumented_duration_ms,
            signals: observation
                .compressed_signals()
                .iter()
                .map(|(family, bitmap)| Ok(((*family).into(), BitmapV1::from_bitmap(bitmap)?)))
                .collect::<Result<_, ArtifactError>>()?,
            // The model-level `TestObservation` carries no mutation data
            // (that only exists post-hoc, from a `mutate` run); callers that
            // have quality scores patch this field in afterward, the same
            // way `AnalysisArtifactV1::baseline_wall_time_ms` is patched in
            // after `try_from_models` rather than threaded through it.
            mutation_quality: None,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SignalElementV1 {
    pub family: SignalFamilyV1,
    pub element_id: u32,
    pub canonical_key: String,
    pub display: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PortfolioEvidenceV1 {
    pub key: TestKeyV1,
    pub evidence: SelectionEvidenceV1,
}

impl From<&PortfolioEvidence> for PortfolioEvidenceV1 {
    fn from(evidence: &PortfolioEvidence) -> Self {
        Self {
            key: (&evidence.key).into(),
            evidence: (&evidence.evidence).into(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PortfolioV1 {
    pub name: PortfolioNameV1,
    pub selected: Vec<TestKeyV1>,
    pub estimated_work_ms: u64,
    pub covered: BTreeMap<SignalFamilyV1, u64>,
    pub observable: BTreeMap<SignalFamilyV1, u64>,
    pub verified: bool,
    pub evidence: Vec<PortfolioEvidenceV1>,
}

impl From<&Portfolio> for PortfolioV1 {
    fn from(portfolio: &Portfolio) -> Self {
        let mut selected = portfolio
            .selected
            .iter()
            .map(TestKeyV1::from)
            .collect::<Vec<_>>();
        selected.sort();

        Self {
            name: portfolio.name.into(),
            selected,
            estimated_work_ms: portfolio.estimated_work_ms,
            covered: signal_counts_to_v1(&portfolio.covered),
            observable: signal_counts_to_v1(&portfolio.observable),
            verified: portfolio.verified,
            evidence: portfolio
                .evidence
                .iter()
                .map(PortfolioEvidenceV1::from)
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ParetoPointV1 {
    pub selected: Vec<TestKeyV1>,
    pub estimated_work_ms: u64,
    pub covered: BTreeMap<SignalFamilyV1, u64>,
    pub observable: BTreeMap<SignalFamilyV1, u64>,
}

impl From<&ParetoPoint> for ParetoPointV1 {
    fn from(point: &ParetoPoint) -> Self {
        let mut selected = point
            .selected
            .iter()
            .map(TestKeyV1::from)
            .collect::<Vec<_>>();
        selected.sort();

        Self {
            selected,
            estimated_work_ms: point.estimated_work_ms,
            covered: signal_counts_to_v1(&point.covered),
            observable: signal_counts_to_v1(&point.observable),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ValidationV1 {
    pub verified: bool,
    pub expected: BTreeMap<SignalFamilyV1, u64>,
    pub missing: BTreeMap<SignalFamilyV1, BitmapV1>,
    pub unexpected: BTreeMap<SignalFamilyV1, BitmapV1>,
    pub observed_wall_time_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiagnosticV1 {
    pub phase: CampaignPhaseV1,
    pub code: String,
    pub summary: String,
    pub detail_path: Option<String>,
    pub truncated: bool,
}

/// Campaign-level `mutate` counters, set once a `mutate` run has scored the
/// campaign. Mirrors `workflow::MutateSummary`'s field names, minus the
/// counters (`mutants_unviable`, `pairs_not_discovered`, `campaign_id`) that
/// are process-run diagnostics rather than durable campaign state.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MutationSummaryV1 {
    pub generated: u64,
    pub tested: u64,
    pub dropped_by_budget: u64,
}

// `Eq` is deliberately not derived here (see `TestObservationV1`'s comment):
// `tests: Vec<TestObservationV1>` now carries an `Option<f64>`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AnalysisArtifactV1 {
    pub campaign: CampaignV1,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_wall_time_ms: Option<u64>,
    pub tests: Vec<TestObservationV1>,
    pub signal_elements: Vec<SignalElementV1>,
    pub portfolios: Vec<PortfolioV1>,
    pub pareto: Vec<ParetoPointV1>,
    pub validation: Option<ValidationV1>,
    pub diagnostics: Vec<DiagnosticV1>,
    /// Present only once `testsweeper mutate` has run for this campaign.
    /// Absent (and, per-test, `TestObservationV1.mutation_quality` also
    /// `None` for every test) on every campaign that only ever ran
    /// `analyze` -- old stored artifacts have no such field at all, and
    /// `#[serde(default)]` reads that back as `None` rather than failing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutation_summary: Option<MutationSummaryV1>,
}

impl AnalysisArtifactV1 {
    pub fn try_from_models(
        campaign: &Campaign,
        signal_elements: Vec<SignalElementV1>,
        portfolios: &[Portfolio],
        pareto: &[ParetoPoint],
        validation: Option<ValidationV1>,
        diagnostics: Vec<DiagnosticV1>,
    ) -> Result<Self, ArtifactError> {
        Ok(Self {
            campaign: campaign.into(),
            baseline_wall_time_ms: None,
            tests: campaign
                .observations
                .iter()
                .map(TestObservationV1::try_from)
                .collect::<Result<_, _>>()?,
            signal_elements,
            portfolios: portfolios.iter().map(PortfolioV1::from).collect(),
            pareto: pareto.iter().map(ParetoPointV1::from).collect(),
            validation,
            diagnostics,
            mutation_summary: None,
        })
    }
}

fn signal_counts_to_v1(counts: &BTreeMap<SignalFamily, u64>) -> BTreeMap<SignalFamilyV1, u64> {
    counts
        .iter()
        .map(|(family, count)| ((*family).into(), *count))
        .collect()
}

fn signal_counts_from_v1(counts: BTreeMap<SignalFamilyV1, u64>) -> BTreeMap<SignalFamily, u64> {
    counts
        .into_iter()
        .map(|(family, count)| (family.into(), count))
        .collect()
}
