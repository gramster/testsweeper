use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use cargo_metadata::MetadataCommand;
use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use thiserror::Error;
use uuid::Uuid;

use crate::artifact::{
    AnalysisArtifactV1, ArtifactEnvelope, ArtifactError, BitmapV1, DiagnosticV1, SignalElementV1,
    ValidationV1, save_json,
};
use crate::model::{
    Campaign, CampaignPhase, CampaignStatus, Outcome, Portfolio, PortfolioName, SignalFamily,
    TestKey, TestObservation, TimingStats,
};
use crate::optimize::{
    OptimizationInput, OptimizationResult, OptimizationTest, OptimizeError, SignalSet, optimize,
};
use crate::process::{CommandRunner, CommandSpec, ProcessError, StdoutCapture};
use crate::report::{RenderError, RenderedPaths, write_all_renderers_with_fingerprint_inputs};
use crate::rust::baseline::BaselineError;
use crate::rust::discovery::DiscoveryError;
use crate::rust::{
    BaselineRequest, BaselineResult, BaselineStatus, CollectError, CollectRequest,
    CollectionStatus, CollectionSummary, CollectorOptions, CollectorRequest, CoverageFilters,
    CoverageParseError, DiscoveryRequest, DoctorError, DoctorOptions, InstrumentedCatalog,
    RustCollector, TestCatalog, ValidationRequest, discover_tests, doctor, portfolio_filterset,
    probe_tool_versions, run_baseline, run_filterset,
};
use crate::store::{
    CampaignSeed, EnvironmentKey, FingerprintInput, FingerprintSet, RefreshMode, Store, StoreError,
    StoredSignalElement, compute_fingerprints,
};

pub struct AnalyzeWorkflow<'a, C: CollectorApi + ?Sized = RustCollector<'a>> {
    runner: &'a dyn CommandRunner,
    store: &'a mut Store,
    collector: &'a C,
    phase_events: Vec<String>,
}

impl<'a, C: CollectorApi + ?Sized> AnalyzeWorkflow<'a, C> {
    pub fn new(runner: &'a dyn CommandRunner, store: &'a mut Store, collector: &'a C) -> Self {
        Self {
            runner,
            store,
            collector,
            phase_events: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn phase_events(&self) -> &[String] {
        &self.phase_events
    }

    pub fn run(&mut self, request: AnalyzeRequest) -> Result<ArtifactEnvelope, WorkflowError> {
        self.note(CampaignPhase::Doctor);
        let tools = match request.injected_doctor.clone() {
            Some(report) => report,
            None => doctor(self.runner, request.doctor_options())?,
        };

        self.note(CampaignPhase::Discover);
        let catalog = match request.injected_catalog.clone() {
            Some(catalog) => catalog,
            None => discover_tests(self.runner, &request.discovery())?,
        };

        self.phase_events.push("fingerprint".to_owned());
        let fingerprint_input = request.fingerprint_input(&tools)?;
        let fingerprints = match request.injected_fingerprints.clone() {
            Some(fingerprints) => fingerprints,
            None => compute_fingerprints(&fingerprint_input)?,
        };
        let campaign = self
            .store
            .begin_or_resume(&request.seed(&fingerprints), request.refresh_mode)?;
        if request.refresh_mode == RefreshMode::Reuse && campaign.status == CampaignStatus::Complete
        {
            let stored = self.store.load_campaign(&campaign.id)?;
            if let Some((artifact, _)) = load_report_state(&stored.metadata)? {
                return Ok(artifact);
            }
        }

        match self.run_campaign(
            &request,
            &catalog,
            &fingerprints,
            &fingerprint_input,
            campaign.clone(),
        ) {
            Ok(artifact) => Ok(artifact),
            Err(error) => {
                if matches!(error, WorkflowError::ExactValidationFailed) {
                    return Err(error);
                }
                self.persist_failure(&request, &campaign, &error)?;
                Err(error)
            }
        }
    }

    fn run_campaign(
        &mut self,
        request: &AnalyzeRequest,
        catalog: &TestCatalog,
        fingerprints: &FingerprintSet,
        fingerprint_input: &FingerprintInput,
        campaign: Campaign,
    ) -> Result<ArtifactEnvelope, WorkflowError> {
        self.set_phase(&campaign, CampaignPhase::Baseline)?;
        let baseline = match request.injected_baseline.clone() {
            Some(baseline) => baseline,
            None => run_baseline(self.runner, &request.baseline(catalog))?,
        };
        let mut metadata = self.store.load_campaign(&campaign.id)?.metadata;
        record_baseline_wall_time(&mut metadata, baseline.wall_time_ms);
        self.store.update_metadata(&campaign.id, metadata)?;
        if baseline.status != BaselineStatus::Complete {
            return Err(WorkflowError::IncompleteBaseline);
        }

        self.set_phase(&campaign, CampaignPhase::Instrument)?;
        let instrumented = self.collector.build(&request.collector(catalog))?;

        self.set_phase(&campaign, CampaignPhase::Observe)?;
        let mut collect_request = request.collection(
            &campaign,
            instrumented.clone(),
            baseline_durations(&baseline),
            self.store,
        )?;
        let collection = self.collector.collect_remaining(&mut collect_request)?;
        if collection.status != CollectionStatus::Complete {
            return Err(WorkflowError::IncompleteCollection);
        }

        self.set_phase(&campaign, CampaignPhase::Optimize)?;
        let stored = self.store.load_campaign(&campaign.id)?;
        let input = optimization_input(
            self.store,
            &stored.campaign,
            &stored.semantic_fingerprint,
            &stored.environment,
        )?;
        let mut optimized = optimize(&input)?;

        self.set_phase(&campaign, CampaignPhase::Validate)?;
        let execution = prepare_selected_portfolio(
            request,
            &campaign.id.0,
            &fingerprints.campaign.0,
            fingerprint_input,
            PortfolioName::Exact,
            &optimized.exact.selected,
        )?;
        let mut validation_request = request.validation(
            &campaign,
            instrumented,
            &execution,
            &optimized.exact.selected,
            self.store,
        )?;
        let freshly_observed = self
            .collector
            .collect_validation(&mut validation_request)?
            .into_iter()
            .map(|(family, elements)| (family, elements.into_iter().collect()))
            .collect();
        let validation = validate_exact(&input.universe, &freshly_observed);
        optimized.exact.verified = validation.verified;
        if !validation.verified {
            let validation_v1 = validation.to_v1(0)?;
            self.set_phase(&campaign, CampaignPhase::Render)?;
            let stored = self.store.load_campaign(&campaign.id)?;
            self.persist_artifact(
                request,
                stored.campaign,
                CampaignStatus::Incomplete,
                portfolios(&optimized),
                optimized.pareto,
                Some(validation_v1),
                vec![DiagnosticV1 {
                    phase: crate::artifact::CampaignPhaseV1::Validate,
                    code: "exact_validation_failed".to_owned(),
                    summary: "fresh Exact coverage did not match the campaign universe".to_owned(),
                    detail_path: None,
                    truncated: false,
                }],
                Some(fingerprint_input),
            )?;
            return Err(WorkflowError::ExactValidationFailed);
        }
        let ordinary_execution = timed_nextest_run(
            self.runner,
            &nextest_run_command(&request.cwd, &request.cargo_args, &execution),
        )?;
        let validation_v1 = validation.to_v1(ordinary_execution.wall_time_ms)?;

        self.set_phase(&campaign, CampaignPhase::Render)?;
        let stored = self.store.load_campaign(&campaign.id)?;
        self.persist_artifact(
            request,
            stored.campaign,
            CampaignStatus::Complete,
            portfolios(&optimized),
            optimized.pareto,
            Some(validation_v1),
            Vec::new(),
            Some(fingerprint_input),
        )
    }

    fn persist_failure(
        &mut self,
        request: &AnalyzeRequest,
        campaign: &Campaign,
        error: &WorkflowError,
    ) -> Result<(), WorkflowError> {
        let phase = self.store.load_campaign(&campaign.id)?.campaign.phase;
        self.note(CampaignPhase::Render);
        let stored = self.store.load_campaign(&campaign.id)?;
        self.persist_artifact(
            request,
            stored.campaign,
            CampaignStatus::Incomplete,
            Vec::new(),
            Vec::new(),
            None,
            vec![diagnostic_for_error(phase, error)],
            None,
        )?;
        Ok(())
    }

    fn set_phase(
        &mut self,
        campaign: &Campaign,
        phase: CampaignPhase,
    ) -> Result<(), WorkflowError> {
        self.note(phase);
        self.store.set_phase(&campaign.id, phase)?;
        Ok(())
    }

    fn note(&mut self, phase: CampaignPhase) {
        self.phase_events
            .push(format!("{phase:?}").to_ascii_lowercase());
    }

    #[allow(clippy::too_many_arguments)]
    fn persist_artifact(
        &mut self,
        request: &AnalyzeRequest,
        campaign: Campaign,
        status: CampaignStatus,
        portfolios: Vec<Portfolio>,
        pareto: Vec<crate::model::ParetoPoint>,
        validation: Option<ValidationV1>,
        diagnostics: Vec<DiagnosticV1>,
        fingerprint_input: Option<&FingerprintInput>,
    ) -> Result<ArtifactEnvelope, WorkflowError> {
        let mut stored = self.store.load_campaign(&campaign.id)?;
        stored.campaign.status = status;
        let mut metadata = stored.metadata.clone();
        let signal_elements = stored
            .signal_elements
            .into_iter()
            .map(signal_element_v1)
            .collect();
        let mut analysis = AnalysisArtifactV1::try_from_models(
            &stored.campaign,
            signal_elements,
            &portfolios,
            &pareto,
            validation,
            diagnostics,
        )?;
        analysis.baseline_wall_time_ms = metadata
            .get("baseline_wall_time_ms")
            .and_then(Value::as_u64);
        let mut envelope = ArtifactEnvelope::v1(analysis);
        let fingerprint_inputs = fingerprint_input
            .map(PortfolioFingerprintInputs::from)
            .map(serde_json::to_value)
            .transpose()?;

        // Commit the campaign's final status and report state BEFORE any
        // artifact or portfolio manifest file becomes visible on disk. A
        // file claiming a "verified" Exact manifest must never exist unless
        // the database has already durably recorded that certification —
        // otherwise a crash after the file writes below but before this
        // commit could leave a runnable "verified" manifest on disk while
        // the campaign is still recorded in-progress or incomplete.
        persist_report_state(&mut metadata, &envelope, fingerprint_inputs.clone())?;
        self.store
            .finish_with_metadata(&campaign.id, status, metadata.clone())?;

        if let Some(parent) = request.artifact_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        save_json(&request.artifact_path, &envelope)?;
        if let Err(error) = write_all_renderers_with_fingerprint_inputs(
            &envelope,
            &request.work_dir,
            fingerprint_inputs.as_ref(),
        ) {
            let (summary, truncated) = bounded_text(&error.to_string(), 1024);
            envelope.analysis.diagnostics.push(DiagnosticV1 {
                phase: crate::artifact::CampaignPhaseV1::Render,
                code: "report_render_failed".to_owned(),
                summary,
                detail_path: None,
                truncated,
            });
            save_json(&request.artifact_path, &envelope)?;
            // Best-effort follow-up: record the render failure in metadata
            // too. Not safety-critical like the commit above — the
            // campaign's certification status and report state are already
            // durably persisted regardless of whether this succeeds.
            persist_report_state(&mut metadata, &envelope, fingerprint_inputs.clone())?;
            self.store.update_metadata(&campaign.id, metadata)?;
        }
        Ok(envelope)
    }
}

pub trait CollectorApi {
    fn build(&self, request: &CollectorRequest) -> Result<InstrumentedCatalog, WorkflowError>;
    fn collect_remaining(
        &self,
        request: &mut CollectRequest<'_>,
    ) -> Result<CollectionSummary, WorkflowError>;
    fn collect_validation(
        &self,
        request: &mut ValidationRequest<'_>,
    ) -> Result<BTreeMap<SignalFamily, Vec<u32>>, WorkflowError>;
}

impl CollectorApi for RustCollector<'_> {
    fn build(&self, request: &CollectorRequest) -> Result<InstrumentedCatalog, WorkflowError> {
        RustCollector::build(self, request).map_err(WorkflowError::from)
    }

    fn collect_remaining(
        &self,
        request: &mut CollectRequest<'_>,
    ) -> Result<CollectionSummary, WorkflowError> {
        RustCollector::collect_remaining(self, request).map_err(WorkflowError::from)
    }

    fn collect_validation(
        &self,
        request: &mut ValidationRequest<'_>,
    ) -> Result<BTreeMap<SignalFamily, Vec<u32>>, WorkflowError> {
        RustCollector::collect_validation(self, request).map_err(WorkflowError::from)
    }
}

#[derive(Clone, Debug)]
pub struct AnalyzeRequest {
    pub manifest_path: PathBuf,
    pub cwd: PathBuf,
    pub workspace_root: PathBuf,
    pub package_roots: Vec<PathBuf>,
    pub branch: bool,
    pub refresh_mode: RefreshMode,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub cargo_args: Vec<String>,
    pub work_dir: PathBuf,
    pub artifact_path: PathBuf,
    pub families: Vec<SignalFamily>,
    pub cancelled: Arc<AtomicBool>,
    pub injected_doctor: Option<crate::rust::DoctorReport>,
    pub injected_catalog: Option<TestCatalog>,
    pub injected_baseline: Option<BaselineResult>,
    pub injected_fingerprints: Option<FingerprintSet>,
}

impl AnalyzeRequest {
    pub fn from_cli(
        manifest_path: PathBuf,
        branch: bool,
        refresh: bool,
        include: Vec<String>,
        exclude: Vec<String>,
        cargo_args: Vec<String>,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Self, WorkflowError> {
        let manifest_path = absolutize(manifest_path)?;
        let cwd = manifest_path
            .parent()
            .ok_or_else(|| WorkflowError::MissingParent(manifest_path.clone()))?
            .to_path_buf();
        let layout = workspace_layout(&manifest_path)?;
        let work_dir = layout.workspace_root.join("target/testsweeper");
        Ok(Self {
            manifest_path,
            cwd,
            workspace_root: layout.workspace_root,
            package_roots: layout.package_roots,
            branch,
            refresh_mode: if refresh {
                RefreshMode::Refresh
            } else {
                RefreshMode::Reuse
            },
            include,
            exclude,
            cargo_args,
            artifact_path: work_dir.join("artifact.json"),
            work_dir,
            families: if branch {
                vec![SignalFamily::Regions, SignalFamily::Branches]
            } else {
                vec![SignalFamily::Regions]
            },
            cancelled,
            injected_doctor: None,
            injected_catalog: None,
            injected_baseline: None,
            injected_fingerprints: None,
        })
    }

    #[cfg(test)]
    pub fn for_workspace(manifest_path: PathBuf) -> Self {
        let manifest_path = absolutize(manifest_path).unwrap();
        let cwd = manifest_path.parent().unwrap().to_path_buf();
        let key_a = test_key("fixture", "covers_shared");
        let key_b = test_key("fixture", "covers_unique");
        let campaign = crate::model::CampaignFingerprint("fingerprint-a".to_owned());
        let environment = EnvironmentKey {
            os: "test-os".to_owned(),
            architecture: "test-arch".to_owned(),
            target_triple: "host".to_owned(),
            cargo_profile: "debug".to_owned(),
            cpu_count: 1,
        };
        Self {
            manifest_path,
            cwd: cwd.clone(),
            workspace_root: cwd.clone(),
            package_roots: vec![cwd.clone()],
            branch: false,
            refresh_mode: RefreshMode::Reuse,
            include: Vec::new(),
            exclude: Vec::new(),
            cargo_args: Vec::new(),
            work_dir: cwd.join("target/testsweeper"),
            artifact_path: cwd.join("target/testsweeper/artifact.json"),
            families: vec![SignalFamily::Regions],
            cancelled: Arc::new(AtomicBool::new(false)),
            injected_doctor: Some(crate::rust::DoctorReport {
                ready: true,
                os: "test".to_owned(),
                rustc_version: "rustc 1.0".to_owned(),
                nextest_version: "nextest 1.0".to_owned(),
                llvm_cov_version: "llvm-cov 1.0".to_owned(),
                branch_requested: false,
                cargo_mutants_version: String::new(),
                mutants_requested: false,
            }),
            injected_catalog: Some(TestCatalog {
                tests: vec![
                    crate::rust::DiscoveredTest {
                        key: key_a.clone(),
                        binary_path: cwd.join("target/debug/deps/fixture"),
                        cwd: cwd.clone(),
                        ignored: false,
                    },
                    crate::rust::DiscoveredTest {
                        key: key_b.clone(),
                        binary_path: cwd.join("target/debug/deps/fixture"),
                        cwd,
                        ignored: false,
                    },
                ],
            }),
            injected_baseline: Some(BaselineResult {
                observations: vec![
                    TestObservation {
                        key: key_a,
                        outcome: Outcome::Passed,
                        duration_ms: 10,
                        instrumented_duration_ms: None,
                        signals: BTreeMap::new(),
                    },
                    TestObservation {
                        key: key_b,
                        outcome: Outcome::Passed,
                        duration_ms: 20,
                        instrumented_duration_ms: None,
                        signals: BTreeMap::new(),
                    },
                ],
                missing: Vec::new(),
                wall_time_ms: 30,
                status: BaselineStatus::Complete,
            }),
            injected_fingerprints: Some(FingerprintSet {
                campaign,
                semantic: "semantic-a".to_owned(),
                environment,
            }),
        }
    }

    fn doctor_options(&self) -> DoctorOptions {
        DoctorOptions {
            branch: self.branch,
            mutants: false,
        }
    }

    fn discovery(&self) -> DiscoveryRequest {
        DiscoveryRequest {
            cargo_args: self.cargo_args.clone(),
            cwd: self.cwd.clone(),
            tool_config_path: self.work_dir.join("discovery.toml"),
        }
    }

    fn fingerprint_input(
        &self,
        tools: &crate::rust::DoctorReport,
    ) -> Result<FingerprintInput, WorkflowError> {
        Ok(FingerprintInput {
            files: vec![self.manifest_path.clone()],
            cargo_args: self.cargo_args.clone(),
            environment: selected_environment(),
            tool_versions: BTreeMap::from([
                ("rustc".to_owned(), tools.rustc_version.clone()),
                ("nextest".to_owned(), tools.nextest_version.clone()),
                ("llvm-cov".to_owned(), tools.llvm_cov_version.clone()),
            ]),
            coverage_options: BTreeMap::from([
                ("branch".to_owned(), self.branch.to_string()),
                ("include".to_owned(), serde_json::to_string(&self.include)?),
                ("exclude".to_owned(), serde_json::to_string(&self.exclude)?),
            ]),
        })
    }

    fn seed(&self, fingerprints: &FingerprintSet) -> CampaignSeed {
        CampaignSeed {
            fingerprint: fingerprints.campaign.clone(),
            semantic_fingerprint: fingerprints.semantic.clone(),
            environment: fingerprints.environment.clone(),
            metadata: json!({
                "manifest_path": self.manifest_path,
                "workspace_root": self.workspace_root,
                "cargo_args": self.cargo_args,
                "branch": self.branch,
                "include": self.include,
                "exclude": self.exclude,
            }),
        }
    }

    fn baseline(&self, catalog: &TestCatalog) -> BaselineRequest {
        BaselineRequest {
            cargo_args: self.cargo_args.clone(),
            cwd: self.cwd.clone(),
            tool_config_path: self.work_dir.join("baseline.toml"),
            junit_path: self.work_dir.join("baseline.xml"),
            catalog: catalog.clone(),
        }
    }

    fn collector(&self, catalog: &TestCatalog) -> CollectorRequest {
        CollectorRequest {
            cargo_args: self.cargo_args.clone(),
            cwd: self.cwd.clone(),
            tool_config_path: self.work_dir.join("instrumented-discovery.toml"),
            build_dir: self.work_dir.join("instrumented"),
            catalog: catalog.clone(),
            branch: self.branch,
        }
    }

    fn collection<'a>(
        &self,
        campaign: &Campaign,
        catalog: InstrumentedCatalog,
        baseline_durations: BTreeMap<TestKey, u64>,
        store: &'a mut Store,
    ) -> Result<CollectRequest<'a>, WorkflowError> {
        Ok(CollectRequest {
            campaign_id: campaign.id.clone(),
            store,
            catalog,
            raw_dir: self.work_dir.join("raw").join(&campaign.id.0),
            artifact_dir: self.work_dir.join("profiles").join(&campaign.id.0),
            tool_config_dir: self.work_dir.join("collection-config").join(&campaign.id.0),
            filters: CoverageFilters::for_workspace(
                self.workspace_root.clone(),
                self.package_roots.clone(),
                self.include.clone(),
                self.exclude.clone(),
            )?,
            families: self.families.clone(),
            baseline_durations,
            cancelled: self.cancelled.clone(),
        })
    }

    fn validation<'a>(
        &self,
        campaign: &Campaign,
        catalog: InstrumentedCatalog,
        execution: &PortfolioExecution,
        selected: &[TestKey],
        store: &'a mut Store,
    ) -> Result<ValidationRequest<'a>, WorkflowError> {
        Ok(ValidationRequest {
            campaign_id: campaign.id.clone(),
            store,
            catalog,
            raw_dir: self.work_dir.join("validation-raw").join(&campaign.id.0),
            artifact_dir: self
                .work_dir
                .join("validation-profiles")
                .join(&campaign.id.0),
            profile: execution.profile.clone(),
            tool_config_path: execution.tool_config_path.clone(),
            filters: CoverageFilters::for_workspace(
                self.workspace_root.clone(),
                self.package_roots.clone(),
                self.include.clone(),
                self.exclude.clone(),
            )?,
            families: self.families.clone(),
            selected: selected.to_vec(),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Validation {
    pub verified: bool,
    pub expected: SignalSet,
    pub missing: SignalSet,
    pub unexpected: SignalSet,
}

impl Validation {
    fn to_v1(&self, observed_wall_time_ms: u64) -> Result<ValidationV1, WorkflowError> {
        Ok(ValidationV1 {
            verified: self.verified,
            expected: signal_counts(&self.expected),
            missing: bitmaps_to_v1(&self.missing)?,
            unexpected: bitmaps_to_v1(&self.unexpected)?,
            observed_wall_time_ms,
        })
    }
}

pub fn validate_exact(expected: &SignalSet, observed: &SignalSet) -> Validation {
    let missing = difference_by_family(expected, observed);
    let unexpected = difference_by_family(observed, expected);
    let verified = missing.values().all(RoaringBitmap::is_empty)
        && unexpected.values().all(RoaringBitmap::is_empty);
    Validation {
        verified,
        expected: expected.clone(),
        missing,
        unexpected,
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PortfolioManifest {
    pub schema_major: u16,
    pub campaign_id: String,
    pub campaign_fingerprint: String,
    pub portfolio_name: PortfolioName,
    #[serde(default)]
    pub validation_status: String,
    #[serde(default)]
    pub fingerprint_inputs: Option<PortfolioFingerprintInputs>,
    #[serde(alias = "selected")]
    pub tests: Vec<TestKey>,
    #[serde(default)]
    pub filterset: Option<String>,
    #[serde(default)]
    pub all_observed_tests: Vec<TestKey>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PortfolioFingerprintInputs {
    pub cargo_args: Vec<String>,
    pub tool_versions: BTreeMap<String, String>,
    pub coverage_options: BTreeMap<String, String>,
}

impl From<&FingerprintInput> for PortfolioFingerprintInputs {
    fn from(input: &FingerprintInput) -> Self {
        Self {
            cargo_args: input.cargo_args.clone(),
            tool_versions: input.tool_versions.clone(),
            coverage_options: input.coverage_options.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RunPortfolioRequest {
    pub manifest_path: PathBuf,
    pub workspace_manifest_path: PathBuf,
    pub cwd: PathBuf,
    pub work_dir: PathBuf,
    pub cargo_args: Vec<String>,
    pub allow_stale: bool,
    pub known_only: bool,
}

impl RunPortfolioRequest {
    pub fn from_cli(
        portfolio: String,
        allow_stale: bool,
        known_only: bool,
    ) -> Result<Self, WorkflowError> {
        let cwd = std::env::current_dir()?;
        Self::from_cwd(portfolio, allow_stale, known_only, &cwd)
    }

    pub fn from_cwd(
        portfolio: String,
        allow_stale: bool,
        known_only: bool,
        cwd: &Path,
    ) -> Result<Self, WorkflowError> {
        let cwd = absolutize(cwd.to_path_buf())?;
        let work_dir = workspace_work_dir(&cwd)?;
        Ok(Self {
            manifest_path: work_dir
                .join(format!("portfolio-{}.json", portfolio.to_ascii_lowercase())),
            workspace_manifest_path: cwd.join("Cargo.toml"),
            cwd,
            work_dir,
            cargo_args: Vec::new(),
            allow_stale,
            known_only,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NewTestInclusion {
    /// The manifest carries a non-empty observed set and `--known-only`
    /// wasn't passed: the filter includes tests new since analyze.
    Active,
    /// The manifest predates this feature (empty/absent `all_observed_tests`):
    /// behaves exactly like today, with no way to distinguish "genuinely no
    /// tests observed" from "old manifest" -- both fall back identically,
    /// which is the safe direction.
    ManifestPredatesFeature,
    /// `--known-only` was passed explicitly.
    Disabled,
    /// The manifest carries an explicit raw `filterset` override, which
    /// always wins verbatim regardless of `--known-only`. Not reachable via
    /// any manifest testsweeper itself writes today, but a hand-authored or
    /// externally-generated manifest could set it.
    FiltersetOverride,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunResult {
    pub status: i32,
    pub wall_time_ms: u64,
    pub new_test_inclusion: NewTestInclusion,
}

pub fn run_portfolio(
    runner: &dyn CommandRunner,
    request: RunPortfolioRequest,
) -> Result<RunResult, WorkflowError> {
    let manifest = load_portfolio_manifest(&request.manifest_path)?;
    if manifest.validation_status != "verified" {
        return Err(WorkflowError::UncertifiedPortfolio);
    }
    if let Some(fingerprint_inputs) = &manifest.fingerprint_inputs {
        let tool_versions = probe_tool_versions(runner, &request.cwd)?;
        let current = compute_fingerprints(&FingerprintInput {
            files: vec![request.workspace_manifest_path.clone()],
            cargo_args: fingerprint_inputs.cargo_args.clone(),
            environment: selected_environment(),
            tool_versions: BTreeMap::from([
                ("rustc".to_owned(), tool_versions.rustc),
                ("nextest".to_owned(), tool_versions.nextest),
                ("llvm-cov".to_owned(), tool_versions.llvm_cov),
            ]),
            coverage_options: fingerprint_inputs.coverage_options.clone(),
        })?;
        if manifest.campaign_fingerprint != current.campaign.0 && !request.allow_stale {
            return Err(WorkflowError::StalePortfolio);
        }
    } else if !request.allow_stale {
        return Err(WorkflowError::UnverifiablePortfolio);
    }
    let new_test_inclusion = if manifest.filterset.is_some() {
        NewTestInclusion::FiltersetOverride
    } else if request.known_only {
        NewTestInclusion::Disabled
    } else if manifest.all_observed_tests.is_empty() {
        NewTestInclusion::ManifestPredatesFeature
    } else {
        NewTestInclusion::Active
    };
    let config = write_portfolio_tool_config(&request.work_dir, &manifest, request.known_only)?;
    let mut result = timed_nextest_run(
        runner,
        &nextest_run_command(
            &request.cwd,
            manifest
                .fingerprint_inputs
                .as_ref()
                .map(|inputs| inputs.cargo_args.as_slice())
                .unwrap_or_else(|| request.cargo_args.as_slice()),
            &config,
        ),
    )
    .map_err(|err| match err {
        WorkflowError::PortfolioFailed { command, status } => WorkflowError::PortfolioRunFailed {
            command,
            status,
            new_test_inclusion,
        },
        other => other,
    })?;
    result.new_test_inclusion = new_test_inclusion;
    Ok(result)
}

#[derive(Clone, Debug)]
pub struct MutateRequest {
    pub campaign: Option<crate::model::CampaignId>,
    pub cwd: PathBuf,
    pub workspace_root: PathBuf,
    pub work_dir: PathBuf,
    pub scratch_root: PathBuf,
    pub mutants_budget: usize,
    pub include_mandatory: bool,
    pub refresh: bool,
}

impl MutateRequest {
    pub fn from_cli(
        campaign: Option<crate::model::CampaignId>,
        mutants_budget: usize,
        include_mandatory: bool,
        refresh: bool,
    ) -> Result<Self, WorkflowError> {
        let cwd = std::env::current_dir()?;
        Self::from_cwd(campaign, mutants_budget, include_mandatory, refresh, &cwd)
    }

    pub fn from_cwd(
        campaign: Option<crate::model::CampaignId>,
        mutants_budget: usize,
        include_mandatory: bool,
        refresh: bool,
        cwd: &Path,
    ) -> Result<Self, WorkflowError> {
        let cwd = absolutize(cwd.to_path_buf())?;
        let layout = workspace_layout(&cwd.join("Cargo.toml"))?;
        let work_dir = layout.workspace_root.join("target/testsweeper");
        Ok(Self {
            campaign,
            scratch_root: mutate_scratch_root(&layout.workspace_root),
            workspace_root: layout.workspace_root,
            cwd,
            work_dir,
            mutants_budget,
            include_mandatory,
            refresh,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MutateSummary {
    pub mutants_generated: usize,
    pub mutants_tested: usize,
    pub mutants_dropped_by_budget: usize,
    pub mutants_unviable: usize,
    /// (mutant, test) pairs that could not be run because the test the
    /// campaign observed was not in this run's discovery catalog.
    pub pairs_not_discovered: usize,
    /// stderr from the first mutant build that failed, if any. A single
    /// non-compiling mutant is an ordinary, expected outcome of mutating
    /// arbitrary code -- but every mutant sharing the same `cargo build`
    /// invocation (the trailing cargo args passed through from the analyzed
    /// campaign) means a systemic problem (e.g. a flag `cargo build` doesn't
    /// accept, even though `cargo nextest run` does) looks identical to
    /// ordinary unviable mutants unless this is surfaced.
    pub first_build_failure_stderr: Option<String>,
    pub campaign_id: crate::model::CampaignId,
}

/// Runs mutation testing for one already-analyzed campaign and re-optimizes
/// it with the resulting per-test quality scores.
///
/// Resumable by construction: mutants already listed for the campaign are
/// reused rather than re-listed and re-sampled, and (mutant, test) pairs
/// already recorded are skipped, so an interrupted run picks up where it
/// left off. `--refresh` discards both and starts over.
pub fn run_mutate(
    runner: &dyn CommandRunner,
    store: &mut Store,
    request: MutateRequest,
) -> Result<MutateSummary, WorkflowError> {
    let id = match request.campaign.clone() {
        Some(id) => id,
        None => store
            .latest_campaign_id()?
            .ok_or(WorkflowError::NoCampaigns)?,
    };
    let stored = store.load_campaign(&id)?;
    if stored.campaign.status != CampaignStatus::Complete {
        return Err(WorkflowError::CampaignNotComplete(id));
    }

    let input = optimization_input(
        store,
        &stored.campaign,
        &stored.semantic_fingerprint,
        &stored.environment,
    )?;
    let mut bucket = crate::optimize::ambiguous_middle(&input);
    if request.include_mandatory {
        // Scoring-only widening: mandatory tests are selected unconditionally
        // by the optimizer regardless of their quality score, so measuring
        // them changes what gets *reported*, never what gets *selected*.
        bucket.tests.extend(crate::optimize::find_mandatory(&input));
    }
    let spans = crate::optimize::covered_spans(
        &bucket,
        &stored.campaign.observations,
        &stored.signal_elements,
    );
    let spans_by_test = crate::optimize::covered_spans_by_test(
        &bucket,
        &stored.campaign.observations,
        &stored.signal_elements,
    );

    if request.refresh {
        store.clear_mutants(&id)?;
    }
    let (mutants, dropped_by_budget) =
        load_or_generate_mutants(runner, store, &request, &id, &spans)?;

    let completed = store.completed_mutant_results(&id)?;
    let pending = mutants
        .iter()
        .map(|mutant| {
            let candidates = spans_by_test
                .iter()
                .filter(|(_, covered)| {
                    covered
                        .iter()
                        .any(|(file, span)| *file == mutant.file && span.overlaps(mutant.span))
                })
                .map(|(key, _)| key.clone())
                .filter(|key| !completed.contains(&(mutant.mutant_id.clone(), key.clone())))
                .collect::<Vec<_>>();
            (mutant, candidates)
        })
        .filter(|(_, candidates)| !candidates.is_empty())
        .collect::<Vec<_>>();

    let mut tested = 0usize;
    let mut unviable = 0usize;
    let mut not_discovered = 0usize;
    let mut first_build_failure_stderr: Option<String> = None;
    if !pending.is_empty() {
        let cargo_args: Vec<String> = stored
            .metadata
            .get("cargo_args")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_default();
        // The stored observations only carry `TestKey`s; actually invoking a
        // test needs the `DiscoveredTest` nextest reports. One discovery pass
        // (a single `cargo nextest list`, not one per test) rebuilds that
        // mapping from the same source `analyze` itself uses.
        let catalog = discover_tests(
            runner,
            &DiscoveryRequest {
                cargo_args: cargo_args.clone(),
                cwd: request.cwd.clone(),
                tool_config_path: request.work_dir.join("mutate-discovery.toml"),
            },
        )?;
        let discovered = catalog
            .tests
            .into_iter()
            .map(|test| (test.key.clone(), test))
            .collect::<BTreeMap<_, _>>();

        // Reuses the copy prepared for this workspace's sources when one is
        // there (keeping its build cache warm and reverting any mutant a
        // previous run left applied), re-copying only when the sources on
        // disk have actually changed since that copy was made. The identity
        // is a *fresh* hash of the current source tree, computed on every
        // invocation -- not the campaign's stored (analyze-time) fingerprint,
        // which never changes for a given campaign regardless of later edits
        // to the working tree. Keying reuse on the stale campaign fingerprint
        // would let a second `mutate` run silently reuse a scratch copy made
        // from an earlier, now-superseded edit of the source, scoring
        // mutants against code that no longer exists.
        let live_source_identity = compute_fingerprints(&FingerprintInput {
            files: vec![request.workspace_root.join("Cargo.toml")],
            cargo_args: Vec::new(),
            environment: BTreeMap::new(),
            tool_versions: BTreeMap::new(),
            coverage_options: BTreeMap::new(),
        })?
        .semantic;
        let scratch = crate::rust::ScratchWorkspace::prepare_or_reuse(
            &request.workspace_root,
            &request.scratch_root,
            &live_source_identity,
        )?;
        let tool_config_dir = request.work_dir.join("mutate-config").join(&id.0);
        for (mutant, keys) in pending {
            let candidates = keys
                .iter()
                .filter_map(|key| discovered.get(key).cloned())
                .collect::<Vec<_>>();
            // A test the campaign observed but discovery did not report back
            // cannot be run, so its pairs stay unscored. Counted rather than
            // silently skipped: if this happens for *every* pair (a
            // manifest-path or filter mismatch, say), the run would otherwise
            // print the same "N generated, 0 tested" as a healthy fully
            // resumed run while quietly producing empty quality data.
            not_discovered += keys.len() - candidates.len();
            if candidates.is_empty() {
                continue;
            }
            let results = match crate::rust::run_mutant(
                runner,
                &scratch,
                mutant,
                &candidates,
                &cargo_args,
                &tool_config_dir,
            ) {
                Ok(results) => results,
                // A mutant that doesn't compile is "unviable" in
                // cargo-mutants' own terms: it can neither be killed nor
                // survive, so it carries no signal about any test. Skip it
                // and keep going instead of failing the whole run -- an
                // unviable mutant is an ordinary, expected outcome of
                // mutating arbitrary code, not an error.
                Err(crate::rust::MutateRunError::BuildFailed { stderr, .. }) => {
                    unviable += 1;
                    if first_build_failure_stderr.is_none() {
                        first_build_failure_stderr = Some(stderr);
                    }
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            for (key, outcome) in results {
                store.save_mutant_result(&id, &mutant.mutant_id, &key, outcome)?;
            }
            tested += 1;
        }
    }

    persist_mutation_scored_artifact(store, &id, input, mutants.len(), dropped_by_budget)?;

    Ok(MutateSummary {
        mutants_generated: mutants.len(),
        mutants_tested: tested,
        mutants_dropped_by_budget: dropped_by_budget,
        mutants_unviable: unviable,
        pairs_not_discovered: not_discovered,
        first_build_failure_stderr,
        campaign_id: id,
    })
}

/// Reuses the campaign's already-stored mutants when there are any (a
/// resumed run must not re-list and re-sample, which could pick a different
/// subset if the source or budget changed), otherwise lists, filters to the
/// scored bucket's spans, applies the budget, and stores the result.
fn load_or_generate_mutants(
    runner: &dyn CommandRunner,
    store: &mut Store,
    request: &MutateRequest,
    id: &crate::model::CampaignId,
    spans: &[(String, crate::rust::SourceSpan)],
) -> Result<(Vec<crate::rust::GeneratedMutant>, usize), WorkflowError> {
    let already_stored = store.stored_mutants(id)?;
    if !already_stored.is_empty() {
        let metadata = store.load_campaign(id)?.metadata;
        let dropped = metadata
            .get("mutants_dropped_by_budget")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let mutants = already_stored
            .into_iter()
            .map(|record| crate::rust::GeneratedMutant {
                mutant_id: record.mutant_id,
                file: record.file,
                span: record.span,
                genre: record.genre,
                diff: record.diff,
            })
            .collect();
        return Ok((mutants, usize::try_from(dropped).unwrap_or(usize::MAX)));
    }

    let output = runner.run(&crate::rust::list_mutants_command(
        &request.workspace_root,
        &[],
    ))?;
    if !output.success() {
        return Err(WorkflowError::MutantListFailed {
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    let generated = crate::rust::parse_mutants_list(&output.stdout)?;
    let candidates = crate::optimize::candidate_mutants(&generated, spans);
    let (budgeted, dropped) =
        crate::optimize::apply_budget(candidates, request.mutants_budget, &id.0);
    for mutant in &budgeted {
        store.save_mutant(
            id,
            &crate::store::MutantRecord {
                mutant_id: mutant.mutant_id.clone(),
                file: mutant.file.clone(),
                span: mutant.span,
                genre: mutant.genre.clone(),
                diff: mutant.diff.clone(),
            },
        )?;
    }
    // Recorded so a resumed run -- which never re-lists -- can still report
    // the drop count honestly instead of claiming nothing was dropped.
    let mut metadata = store.load_campaign(id)?.metadata;
    record_mutants_dropped(&mut metadata, dropped);
    store.update_metadata(id, metadata)?;
    Ok((budgeted, dropped))
}

/// Re-runs the optimizer with mutation quality available as a tie-break,
/// then re-persists and re-renders the campaign's artifact.
///
/// This is deliberately not `AnalyzeWorkflow::persist_artifact`: that is a
/// private `&mut self` method coupled to an `AnalyzeRequest` and to a
/// campaign *status transition* (`finish_with_metadata`). `mutate` changes
/// neither the campaign's status nor its collection completeness, so it
/// reuses the same building blocks with `update_metadata` instead.
fn persist_mutation_scored_artifact(
    store: &mut Store,
    id: &crate::model::CampaignId,
    input: OptimizationInput,
    mutants_generated: usize,
    mutants_dropped_by_budget: usize,
) -> Result<(), WorkflowError> {
    let results = store.mutant_results(id)?;
    let scores = crate::optimize::quality_scores(&results);
    let mut scored_input = input;
    for test in &mut scored_input.tests {
        test.mutation_quality = scores.get(&test.key).copied();
    }
    let mut optimized = optimize(&scored_input)?;

    // Reload: the mutant results saved above bumped the campaign's
    // updated_at, and metadata must be re-read rather than reused from the
    // copy loaded at the start of the run.
    let stored = store.load_campaign(id)?;
    let mut metadata = stored.metadata.clone();

    let previous = load_report_state(&metadata)?;

    // `mutate` never re-runs Exact's fresh-coverage validation -- it collects
    // no coverage at all -- so the campaign's existing certification can only
    // be carried forward for *the very same set of tests that was actually
    // validated*. `analyze` treats a failed `validate_exact` as fatal
    // precisely because "these tests, run together, really do reproduce the
    // whole observed union" is an empirical property of one specific
    // selection, never something to assume.
    //
    // Mutation quality is a tie-break inside `build_exact`'s greedy
    // selection, so re-optimizing can legitimately return a different (but
    // coverage-equivalent) Exact set. When it does, that set has never been
    // run and verified, so the certification is dropped: `report` then shows
    // it as unverified and
    // `write_portfolio_manifests_with_fingerprint_inputs` removes
    // `portfolio-exact.json`, which is what tells the user to re-run
    // `analyze`. When the selection is unchanged, dropping the badge would be
    // a pure regression, so it is preserved.
    let previously_validated_exact = previous.as_ref().and_then(|(envelope, _)| {
        envelope
            .analysis
            .portfolios
            .iter()
            .find(|portfolio| portfolio.name == crate::artifact::PortfolioNameV1::Exact)
            .map(|portfolio| portfolio.selected.clone())
    });
    // `PortfolioV1::from` sorts `selected`, so both sides are comparable as
    // sorted vectors (set identity, not selection order -- order only affects
    // reporting, never what gets run).
    let mut newly_selected_exact = optimized
        .exact
        .selected
        .iter()
        .map(crate::artifact::TestKeyV1::from)
        .collect::<Vec<_>>();
    newly_selected_exact.sort();
    let selection_unchanged = previously_validated_exact.as_deref() == Some(&newly_selected_exact);

    let validation = previous
        .as_ref()
        .filter(|_| selection_unchanged)
        .and_then(|(envelope, _)| envelope.analysis.validation.clone());
    // The stored fingerprint inputs are carried forward regardless, for the
    // same reason `report()` preserves them on a plain re-render: they
    // describe the campaign, not the selection, and without them a rewritten
    // manifest becomes unverifiable and `run` refuses it.
    let fingerprint_inputs = previous.and_then(|(_, inputs)| inputs);
    optimized.exact.verified = validation
        .as_ref()
        .is_some_and(|validation| validation.verified);

    let signal_elements = stored
        .signal_elements
        .into_iter()
        .map(signal_element_v1)
        .collect();
    let mut analysis = AnalysisArtifactV1::try_from_models(
        &stored.campaign,
        signal_elements,
        &portfolios(&optimized),
        &optimized.pareto,
        validation,
        Vec::new(),
    )?;
    analysis.baseline_wall_time_ms = metadata
        .get("baseline_wall_time_ms")
        .and_then(Value::as_u64);
    // Per-test scores, the same way `baseline_wall_time_ms` above is patched
    // in after `try_from_models` rather than threaded through it: the
    // model-level `TestObservation` this artifact's `tests` are built from
    // carries no mutation data, so it is filled in here from the `scores`
    // map computed at the top of this function.
    for test in &mut analysis.tests {
        test.mutation_quality = scores
            .get(&crate::model::TestKey::from(test.key.clone()))
            .copied();
    }
    // How many mutants *this invocation* actually ran candidates against is
    // MutateSummary's job to report (it's the useful per-run progress
    // figure) -- on a fully resumed run with nothing left pending, that's
    // legitimately 0, even though the campaign has substantial history. The
    // persisted summary describes the campaign as a whole, so it's derived
    // from the full `results` fetched above (already every (mutant, test)
    // pair ever recorded for this campaign), counting distinct mutant ids.
    let mutants_tested = results
        .iter()
        .map(|(mutant_id, _, _)| mutant_id.as_str())
        .collect::<std::collections::BTreeSet<_>>()
        .len();
    analysis.mutation_summary = Some(crate::artifact::MutationSummaryV1 {
        generated: mutants_generated as u64,
        tested: mutants_tested as u64,
        dropped_by_budget: mutants_dropped_by_budget as u64,
    });
    let envelope = ArtifactEnvelope::v1(analysis);

    // Same ordering rule as `persist_artifact`: the database records the
    // report state before any file claiming a verified Exact manifest can
    // appear on disk.
    persist_report_state(&mut metadata, &envelope, fingerprint_inputs.clone())?;
    store.update_metadata(id, metadata)?;

    let work_dir = stored_work_dir(&stored.metadata)?;
    std::fs::create_dir_all(&work_dir)?;
    save_json(work_dir.join("artifact.json"), &envelope)?;
    write_all_renderers_with_fingerprint_inputs(&envelope, &work_dir, fingerprint_inputs.as_ref())?;
    Ok(())
}

/// The mutate scratch copy lives outside the workspace, in a directory
/// derived deterministically from the (already canonicalized) workspace root
/// so every run on the same workspace finds the same location.
///
/// It deliberately does *not* live under `target/testsweeper/`:
/// `ScratchWorkspace::prepare` refuses (by design, as the safety boundary
/// that keeps this feature from ever touching the real source tree) any
/// scratch root nested inside the source root it copies from, since it
/// `remove_dir_all`s the scratch root before copying into it.
///
/// The copy is intentionally long-lived and is never deleted, exactly like a
/// `target/` directory: `ScratchWorkspace::prepare_or_reuse` re-copies it
/// whenever the live source tree's fingerprint changes, and reusing it in
/// between is what keeps build caches warm and gives crash recovery a marker
/// file to find. The digest is SHA-256 rather than `DefaultHasher`, whose
/// output std explicitly does not guarantee across Rust releases -- a
/// toolchain upgrade would otherwise orphan the previous copy at an
/// unfindable path.
fn mutate_scratch_root(workspace_root: &Path) -> PathBuf {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(workspace_root.as_os_str().as_encoded_bytes());
    let digest = hasher.finalize();
    std::env::temp_dir().join(format!("testsweeper-mutate-scratch-{:x}", digest))
}

#[derive(Debug, Error)]
pub enum WorkflowError {
    #[error(transparent)]
    Doctor(#[from] DoctorError),
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),
    #[error(transparent)]
    Baseline(#[from] BaselineError),
    #[error(transparent)]
    Collect(#[from] CollectError),
    #[error(transparent)]
    Coverage(#[from] CoverageParseError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Optimize(#[from] OptimizeError),
    #[error(transparent)]
    Artifact(#[from] ArtifactError),
    #[error(transparent)]
    Render(#[from] RenderError),
    #[error(transparent)]
    Process(#[from] ProcessError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("failed to resolve Cargo workspace metadata: {0}")]
    Metadata(#[from] cargo_metadata::Error),
    #[error("path {0} has no parent directory")]
    MissingParent(PathBuf),
    #[error("baseline was incomplete")]
    IncompleteBaseline,
    #[error("coverage collection was incomplete")]
    IncompleteCollection,
    #[error("fresh Exact validation did not preserve the campaign coverage union")]
    ExactValidationFailed,
    #[error("portfolio manifest is stale; rerun analyze or use --allow-stale")]
    StalePortfolio,
    #[error("portfolio manifest has no freshness inputs; rerun analyze or use --allow-stale")]
    UnverifiablePortfolio,
    #[error("portfolio manifest is not certified by a complete verified campaign")]
    UncertifiedPortfolio,
    #[error("no campaigns are available to report")]
    NoCampaigns,
    #[error("campaign {0:?} is not complete; run analyze first")]
    CampaignNotComplete(crate::model::CampaignId),
    #[error("`cargo mutants --list` failed: {stderr}")]
    MutantListFailed { stderr: String },
    #[error(transparent)]
    MutantList(#[from] crate::rust::MutantListError),
    #[error(transparent)]
    Scratch(#[from] crate::rust::ScratchError),
    #[error(transparent)]
    MutateRun(#[from] crate::rust::MutateRunError),
    #[error("portfolio command `{command}` exited with status {status}")]
    PortfolioFailed { command: String, status: i32 },
    #[error("portfolio command `{command}` exited with status {status}")]
    PortfolioRunFailed {
        command: String,
        status: i32,
        new_test_inclusion: NewTestInclusion,
    },
}

impl WorkflowError {
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::IncompleteBaseline | Self::IncompleteCollection | Self::ExactValidationFailed => {
                3
            }
            _ => 2,
        }
    }
}

pub fn default_collector<'a>(runner: &'a dyn CommandRunner) -> RustCollector<'a> {
    RustCollector::new(runner, CollectorOptions::default())
}

pub fn report(
    store: &Store,
    campaign: Option<crate::model::CampaignId>,
) -> Result<RenderedPaths, WorkflowError> {
    let id = match campaign {
        Some(id) => id,
        None => store
            .latest_campaign_id()?
            .ok_or(WorkflowError::NoCampaigns)?,
    };
    let stored = store.load_campaign(&id)?;
    if let Some((envelope, fingerprint_inputs)) = load_report_state(&stored.metadata)? {
        let work_dir = stored_work_dir(&stored.metadata)?;
        std::fs::create_dir_all(&work_dir)?;
        save_json(work_dir.join("artifact.json"), &envelope)?;
        return Ok(write_all_renderers_with_fingerprint_inputs(
            &envelope,
            work_dir,
            fingerprint_inputs.as_ref(),
        )?);
    }

    let input = optimization_input(
        store,
        &stored.campaign,
        &stored.semantic_fingerprint,
        &stored.environment,
    )?;
    let optimized = optimize(&input)?;
    let signal_elements = stored
        .signal_elements
        .into_iter()
        .map(signal_element_v1)
        .collect();
    let mut analysis = AnalysisArtifactV1::try_from_models(
        &stored.campaign,
        signal_elements,
        &portfolios(&optimized),
        &optimized.pareto,
        None,
        Vec::new(),
    )?;
    analysis.baseline_wall_time_ms = stored
        .metadata
        .get("baseline_wall_time_ms")
        .and_then(Value::as_u64);
    let envelope = ArtifactEnvelope::v1(analysis);
    let work_dir = stored_work_dir(&stored.metadata)?;
    std::fs::create_dir_all(&work_dir)?;
    save_json(work_dir.join("artifact.json"), &envelope)?;
    Ok(write_all_renderers_with_fingerprint_inputs(
        &envelope, work_dir, None,
    )?)
}

fn prepare_selected_portfolio(
    request: &AnalyzeRequest,
    campaign_id: &str,
    campaign_fingerprint: &str,
    fingerprint_inputs: &FingerprintInput,
    name: PortfolioName,
    selected: &[TestKey],
) -> Result<PortfolioExecution, WorkflowError> {
    if name == PortfolioName::Exact {
        let path = request.work_dir.join("portfolio-exact.json");
        if let Err(error) = std::fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(error.into());
        }
    }
    let manifest = PortfolioManifest {
        schema_major: 1,
        campaign_id: campaign_id.to_owned(),
        campaign_fingerprint: campaign_fingerprint.to_owned(),
        portfolio_name: name,
        validation_status: "pending".to_owned(),
        fingerprint_inputs: Some(fingerprint_inputs.into()),
        tests: selected.to_vec(),
        filterset: None,
        all_observed_tests: Vec::new(),
    };
    write_portfolio_tool_config(&request.work_dir, &manifest, true)
}

fn nextest_run_command(
    cwd: &Path,
    cargo_args: &[String],
    config: &PortfolioExecution,
) -> CommandSpec {
    let mut args = vec![
        "nextest".to_owned(),
        "run".to_owned(),
        "--profile".to_owned(),
        config.profile.clone(),
        "--no-fail-fast".to_owned(),
        "--tool-config-file".to_owned(),
        format!("testsweeper:{}", config.tool_config_path.display()),
    ];
    args.extend(cargo_args.iter().cloned());
    CommandSpec {
        program: OsString::from("cargo"),
        args: args.into_iter().map(OsString::from).collect(),
        cwd: cwd.to_path_buf(),
        env: BTreeMap::new(),
        stdout_capture: StdoutCapture::Bounded,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PortfolioExecution {
    pub profile: String,
    pub tool_config_path: PathBuf,
}

fn write_portfolio_tool_config(
    work_dir: &Path,
    manifest: &PortfolioManifest,
    known_only: bool,
) -> Result<PortfolioExecution, WorkflowError> {
    std::fs::create_dir_all(work_dir)?;
    let profile = format!("testsweeper-{}", Uuid::now_v7().simple());
    let path = work_dir.join(format!("{profile}.toml"));
    let filterset = manifest.filterset.clone().unwrap_or_else(|| {
        if known_only {
            portfolio_filterset(&manifest.tests)
        } else {
            run_filterset(&manifest.tests, &manifest.all_observed_tests)
        }
    });
    std::fs::write(
        &path,
        format!(
            "[profile.{profile}]\nfail-fast = false\nretries = 0\ndefault-filter = {}\n",
            toml_string(&filterset)
        ),
    )?;
    Ok(PortfolioExecution {
        profile,
        tool_config_path: path,
    })
}

fn timed_nextest_run(
    runner: &dyn CommandRunner,
    spec: &CommandSpec,
) -> Result<RunResult, WorkflowError> {
    let started = Instant::now();
    let output = runner.run(spec)?;
    let wall_time_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    if !output.success() {
        return Err(WorkflowError::PortfolioFailed {
            command: spec.display(),
            status: output.status,
        });
    }
    Ok(RunResult {
        status: output.status,
        wall_time_ms,
        new_test_inclusion: NewTestInclusion::Disabled,
    })
}

fn load_portfolio_manifest(path: &Path) -> Result<PortfolioManifest, WorkflowError> {
    Ok(serde_json::from_slice(&std::fs::read(path)?)?)
}

fn optimization_input(
    store: &Store,
    campaign: &Campaign,
    semantic_fingerprint: &str,
    environment: &EnvironmentKey,
) -> Result<OptimizationInput, WorkflowError> {
    let observations = campaign
        .observations
        .iter()
        .filter(|observation| observation.outcome == Outcome::Passed)
        .filter(|observation| {
            observation
                .signals
                .values()
                .any(|signals| !signals.is_empty())
        })
        .cloned()
        .collect::<Vec<_>>();

    let universe = universe_for(&observations);
    let mut tests = Vec::new();
    for observation in observations {
        let timing = timing_stats_for(store, &observation, semantic_fingerprint, environment)?;
        tests.push(OptimizationTest {
            key: observation.key.clone(),
            cost_ms: timing.median_ms.max(1),
            stability_samples: timing.samples,
            mutation_quality: None,
            signals: observation.compressed_signals(),
        });
    }

    Ok(OptimizationInput { tests, universe })
}

fn timing_stats_for(
    store: &Store,
    observation: &TestObservation,
    semantic_fingerprint: &str,
    environment: &EnvironmentKey,
) -> Result<TimingStats, WorkflowError> {
    let history = store.recent_history(&observation.key, environment, 5)?;
    let mut durations = history
        .iter()
        .filter(|sample| sample.outcome == Outcome::Passed)
        .map(|sample| sample.duration_ms)
        .collect::<Vec<_>>();
    if durations.is_empty() {
        durations.push(observation.duration_ms);
    }
    let median_ms = median(&mut durations);
    let mut deviations = durations
        .iter()
        .map(|duration| duration.abs_diff(median_ms))
        .collect::<Vec<_>>();
    let stability_samples = history
        .iter()
        .filter(|sample| sample.semantic_fingerprint == semantic_fingerprint)
        .filter(|sample| sample.outcome == Outcome::Passed)
        .count()
        .try_into()
        .unwrap_or(u32::MAX);

    Ok(TimingStats {
        samples: stability_samples,
        median_ms,
        median_absolute_deviation_ms: median(&mut deviations),
    })
}

fn median(values: &mut [u64]) -> u64 {
    values.sort_unstable();
    match values.len() {
        0 => 0,
        len if len % 2 == 1 => values[len / 2],
        len => (values[(len / 2) - 1] + values[len / 2]) / 2,
    }
}

fn universe_for(observations: &[TestObservation]) -> SignalSet {
    observations.iter().fold(
        BTreeMap::<SignalFamily, RoaringBitmap>::new(),
        |acc, observation| union_sets(&acc, &observation.compressed_signals()),
    )
}

fn union_sets(left: &SignalSet, right: &SignalSet) -> SignalSet {
    let mut union = left.clone();
    for (family, signals) in right {
        let entry = union.entry(*family).or_default();
        *entry |= signals;
    }
    union
}

fn difference_by_family(left: &SignalSet, right: &SignalSet) -> SignalSet {
    left.iter()
        .map(|(family, signals)| {
            let right = right.get(family).cloned().unwrap_or_default();
            (*family, signals - &right)
        })
        .collect()
}

fn signal_counts(signals: &SignalSet) -> BTreeMap<crate::artifact::SignalFamilyV1, u64> {
    signals
        .iter()
        .map(|(family, bitmap)| ((*family).into(), bitmap.len()))
        .collect()
}

fn bitmaps_to_v1(
    signals: &SignalSet,
) -> Result<BTreeMap<crate::artifact::SignalFamilyV1, BitmapV1>, WorkflowError> {
    signals
        .iter()
        .map(|(family, bitmap)| Ok(((*family).into(), BitmapV1::from_bitmap(bitmap)?)))
        .collect()
}

fn portfolios(result: &OptimizationResult) -> Vec<Portfolio> {
    vec![
        result.exact.clone(),
        result.p99.clone(),
        result.p95.clone(),
        result.p90.clone(),
    ]
}

fn baseline_durations(baseline: &BaselineResult) -> BTreeMap<TestKey, u64> {
    baseline
        .observations
        .iter()
        .map(|observation| (observation.key.clone(), observation.duration_ms))
        .collect()
}

fn signal_element_v1(element: StoredSignalElement) -> SignalElementV1 {
    SignalElementV1 {
        family: element.family.into(),
        element_id: element.element_id,
        canonical_key: element.canonical_key,
        display: element.display,
    }
}

fn diagnostic_for_error(phase: CampaignPhase, error: &WorkflowError) -> DiagnosticV1 {
    let (code, summary) = match error {
        WorkflowError::IncompleteBaseline => (
            "incomplete_baseline",
            "baseline did not complete with all selected tests passing".to_owned(),
        ),
        WorkflowError::IncompleteCollection => (
            "incomplete_collection",
            "coverage collection did not complete for every selected test".to_owned(),
        ),
        _ => ("workflow_error", error.to_string()),
    };
    let (summary, truncated) = bounded_text(&summary, 1024);
    DiagnosticV1 {
        phase: phase.into(),
        code: code.to_owned(),
        summary,
        detail_path: None,
        truncated,
    }
}

fn bounded_text(value: &str, max_chars: usize) -> (String, bool) {
    let mut chars = value.chars();
    let summary = chars.by_ref().take(max_chars).collect::<String>();
    let truncated = chars.next().is_some();
    (summary, truncated)
}

fn selected_environment() -> BTreeMap<String, String> {
    std::env::vars()
        .filter(|(key, _)| {
            matches!(
                key.as_str(),
                "RUSTFLAGS"
                    | "RUSTDOCFLAGS"
                    | "CARGO_BUILD_TARGET"
                    | "CARGO_TARGET_DIR"
                    | "CARGO_PROFILE"
                    | "NEXTEST_PROFILE"
            ) || (key.starts_with("CARGO_TARGET_") && key.ends_with("_RUNNER"))
        })
        .collect()
}

fn stored_work_dir(metadata: &serde_json::Value) -> Result<PathBuf, WorkflowError> {
    if let Some(workspace_root) = metadata.get("workspace_root").and_then(Value::as_str) {
        return Ok(PathBuf::from(workspace_root).join("target/testsweeper"));
    }
    let manifest_path = metadata
        .get("manifest_path")
        .and_then(|value| value.as_str())
        .ok_or_else(|| WorkflowError::MissingParent(PathBuf::from("manifest_path")))?;
    let manifest_path = PathBuf::from(manifest_path);
    Ok(workspace_layout(&manifest_path)?
        .workspace_root
        .join("target/testsweeper"))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PersistedReportState {
    artifact: ArtifactEnvelope,
    #[serde(default)]
    fingerprint_inputs: Option<Value>,
}

fn persist_report_state(
    metadata: &mut Value,
    artifact: &ArtifactEnvelope,
    fingerprint_inputs: Option<Value>,
) -> Result<(), WorkflowError> {
    let report_state = serde_json::to_value(PersistedReportState {
        artifact: artifact.clone(),
        fingerprint_inputs,
    })?;

    match metadata {
        Value::Object(object) => {
            object.insert("report_state".to_owned(), report_state);
        }
        _ => {
            *metadata = json!({ "report_state": report_state });
        }
    }

    Ok(())
}

fn record_baseline_wall_time(metadata: &mut Value, wall_time_ms: u64) {
    match metadata {
        Value::Object(object) => {
            object.insert("baseline_wall_time_ms".to_owned(), json!(wall_time_ms));
        }
        _ => {
            *metadata = json!({ "baseline_wall_time_ms": wall_time_ms });
        }
    }
}

fn record_mutants_dropped(metadata: &mut Value, dropped: usize) {
    let dropped = json!(u64::try_from(dropped).unwrap_or(u64::MAX));
    match metadata {
        Value::Object(object) => {
            object.insert("mutants_dropped_by_budget".to_owned(), dropped);
        }
        _ => {
            *metadata = json!({ "mutants_dropped_by_budget": dropped });
        }
    }
}

fn load_report_state(
    metadata: &Value,
) -> Result<Option<(ArtifactEnvelope, Option<Value>)>, WorkflowError> {
    let Some(report_state) = metadata.get("report_state") else {
        return Ok(None);
    };
    let report_state: PersistedReportState = serde_json::from_value(report_state.clone())?;
    Ok(Some((
        report_state.artifact,
        report_state.fingerprint_inputs,
    )))
}

fn absolutize(path: PathBuf) -> Result<PathBuf, std::io::Error> {
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

struct WorkspaceLayout {
    workspace_root: PathBuf,
    package_roots: Vec<PathBuf>,
}

fn workspace_layout(manifest_path: &Path) -> Result<WorkspaceLayout, WorkflowError> {
    let metadata = MetadataCommand::new()
        .manifest_path(manifest_path)
        .no_deps()
        .exec()?;
    let workspace_root = std::fs::canonicalize(metadata.workspace_root.as_std_path())?;
    let mut package_roots = metadata
        .packages
        .iter()
        .filter(|package| metadata.workspace_members.contains(&package.id))
        .filter_map(|package| package.manifest_path.as_std_path().parent())
        .map(std::fs::canonicalize)
        .collect::<Result<Vec<_>, _>>()?;
    package_roots.sort();
    package_roots.dedup();
    if package_roots.is_empty() {
        return Err(WorkflowError::MissingParent(manifest_path.to_path_buf()));
    }
    Ok(WorkspaceLayout {
        workspace_root,
        package_roots,
    })
}

pub fn workspace_work_dir(cwd: &Path) -> Result<PathBuf, WorkflowError> {
    Ok(workspace_layout(&cwd.join("Cargo.toml"))?
        .workspace_root
        .join("target/testsweeper"))
}

fn toml_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    escaped
}

#[cfg(test)]
fn test_key(binary_id: &str, name: &str) -> TestKey {
    TestKey {
        package_id: "path+file:///workspace#fixture@0.1.0".to_owned(),
        target_kind: "lib".to_owned(),
        target_name: "fixture".to_owned(),
        binary_id: binary_id.to_owned(),
        name: name.to_owned(),
        build_platform: crate::model::BuildPlatform::Target,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use roaring::RoaringBitmap;
    use serde_json::json;
    use tempfile::tempdir;

    use crate::model::{Outcome, SignalFamily, TestObservation};
    use crate::process::{CommandOutput, CommandRunner, CommandSpec, ProcessError};
    use crate::rust::{
        BaselineStatus, CollectRequest, CollectionStatus, CollectionSummary, CollectorRequest,
        InstrumentedCatalog,
    };
    use crate::store::Store;

    use super::{
        AnalyzeRequest, AnalyzeWorkflow, CollectorApi, FingerprintInput, RunPortfolioRequest,
        WorkflowError, compute_fingerprints, load_report_state, report, run_mutate, run_portfolio,
        stored_work_dir, test_key, validate_exact, workspace_work_dir,
    };

    #[test]
    fn fake_workflow_stops_after_incomplete_baseline_without_collecting_coverage() {
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let runner = FakeRunner::default();
        let collector = FakeCollector::new(CollectionStatus::Complete);
        let store_path = temp.path().join("cache.sqlite");
        let artifact_path = temp.path().join("target/testsweeper/artifact.json");

        let campaign_id = {
            let mut store = Store::open(&store_path).unwrap();
            let mut workflow = AnalyzeWorkflow::new(&runner, &mut store, &collector);
            let mut request = AnalyzeRequest::for_workspace(temp.path().join("Cargo.toml"));
            request.injected_baseline.as_mut().unwrap().status = BaselineStatus::Incomplete;

            let error = workflow.run(request).unwrap_err();

            assert!(matches!(error, WorkflowError::IncompleteBaseline));
            assert_eq!(collector.events(), Vec::<String>::new());
            assert_eq!(
                workflow.phase_events(),
                &["doctor", "discover", "fingerprint", "baseline", "render"]
            );
            drop(workflow);
            let campaign = store
                .begin_or_resume(
                    &AnalyzeRequest::for_workspace(temp.path().join("Cargo.toml")).seed(
                        &AnalyzeRequest::for_workspace(temp.path().join("Cargo.toml"))
                            .injected_fingerprints
                            .unwrap(),
                    ),
                    crate::store::RefreshMode::Reuse,
                )
                .unwrap();
            campaign.id
        };

        let stored = Store::open(&store_path)
            .unwrap()
            .load_campaign(&campaign_id)
            .unwrap();
        assert_eq!(stored.campaign.phase, crate::model::CampaignPhase::Baseline);
        assert_eq!(
            stored.campaign.status,
            crate::model::CampaignStatus::Incomplete
        );
        let artifact: crate::artifact::ArtifactEnvelope =
            serde_json::from_slice(&std::fs::read(artifact_path).unwrap()).unwrap();
        assert_eq!(
            artifact.analysis.campaign.status,
            crate::artifact::CampaignStatusV1::Incomplete
        );
        assert_eq!(artifact.analysis.diagnostics.len(), 1);
        assert_eq!(artifact.analysis.diagnostics[0].code, "incomplete_baseline");
    }

    #[test]
    fn member_manifest_uses_workspace_level_testsweeper_state() {
        let temp = tempdir().unwrap();
        write_multi_member_workspace(temp.path());

        let request = AnalyzeRequest::from_cli(
            temp.path().join("member-a/Cargo.toml"),
            false,
            false,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
        let workspace_root = std::fs::canonicalize(temp.path()).unwrap();

        assert_eq!(
            std::fs::canonicalize(&request.cwd).unwrap(),
            workspace_root.join("member-a")
        );
        assert_eq!(request.work_dir, workspace_root.join("target/testsweeper"));
        assert_eq!(
            request.artifact_path,
            workspace_root.join("target/testsweeper/artifact.json")
        );
        assert_eq!(
            request.package_roots,
            vec![
                workspace_root.join("member-a"),
                workspace_root.join("member-b")
            ]
        );
    }

    #[test]
    fn root_and_member_analyze_report_run_share_state_but_keep_manifest_scope() {
        let temp = tempdir().unwrap();
        write_multi_member_workspace(temp.path());
        let workspace_root = std::fs::canonicalize(temp.path()).unwrap();
        let member_root = workspace_root.join("member-a");

        let root_analyze = AnalyzeRequest::from_cli(
            workspace_root.join("Cargo.toml"),
            false,
            false,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
        let member_analyze = AnalyzeRequest::from_cli(
            member_root.join("Cargo.toml"),
            false,
            false,
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
        let expected_work_dir = workspace_root.join("target/testsweeper");

        assert_eq!(root_analyze.work_dir, expected_work_dir);
        assert_eq!(member_analyze.work_dir, expected_work_dir);
        assert_eq!(root_analyze.cwd, workspace_root);
        assert_eq!(member_analyze.cwd, member_root);
        assert_eq!(
            workspace_work_dir(&root_analyze.cwd).unwrap(),
            expected_work_dir
        );
        assert_eq!(
            workspace_work_dir(&member_analyze.cwd).unwrap(),
            expected_work_dir
        );

        let root_run =
            RunPortfolioRequest::from_cwd("exact".to_owned(), false, false, &root_analyze.cwd)
                .unwrap();
        let member_run =
            RunPortfolioRequest::from_cwd("exact".to_owned(), false, false, &member_analyze.cwd)
                .unwrap();
        assert_eq!(root_run.work_dir, expected_work_dir);
        assert_eq!(member_run.work_dir, expected_work_dir);
        assert_eq!(root_run.manifest_path, member_run.manifest_path);
        assert_eq!(root_run.cwd, workspace_root);
        assert_eq!(member_run.cwd, member_root);
        assert_eq!(
            root_run.workspace_manifest_path,
            workspace_root.join("Cargo.toml")
        );
        assert_eq!(
            member_run.workspace_manifest_path,
            member_root.join("Cargo.toml")
        );

        let fingerprints = AnalyzeRequest::for_workspace(workspace_root.join("Cargo.toml"))
            .injected_fingerprints
            .unwrap();
        let root_metadata = root_analyze.seed(&fingerprints).metadata;
        let member_metadata = member_analyze.seed(&fingerprints).metadata;
        assert_eq!(
            root_metadata["workspace_root"],
            workspace_root.to_string_lossy().as_ref()
        );
        assert_eq!(
            member_metadata["manifest_path"],
            member_root.join("Cargo.toml").to_string_lossy().as_ref()
        );
        assert_eq!(stored_work_dir(&root_metadata).unwrap(), expected_work_dir);
        assert_eq!(
            stored_work_dir(&member_metadata).unwrap(),
            expected_work_dir
        );
        assert_eq!(
            stored_work_dir(&json!({
                "manifest_path": member_root.join("Cargo.toml")
            }))
            .unwrap(),
            expected_work_dir
        );
    }

    #[test]
    fn exact_certification_uses_fresh_selected_suite_coverage() {
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();
        let runner = FakeRunner::default();
        let collector = FakeCollector::with_validation_signals(
            CollectionStatus::Complete,
            BTreeMap::from([(SignalFamily::Regions, vec![1])]),
        );
        let stale_exact = temp.path().join("target/testsweeper/portfolio-exact.json");
        std::fs::create_dir_all(stale_exact.parent().unwrap()).unwrap();
        std::fs::write(&stale_exact, b"stale prior manifest\n").unwrap();
        let mut workflow = AnalyzeWorkflow::new(&runner, &mut store, &collector);

        let error = workflow
            .run(AnalyzeRequest::for_workspace(
                temp.path().join("Cargo.toml"),
            ))
            .unwrap_err();
        assert!(matches!(error, WorkflowError::ExactValidationFailed));

        let artifact =
            crate::artifact::load_json(temp.path().join("target/testsweeper/artifact.json"))
                .unwrap();
        assert_eq!(
            artifact.analysis.campaign.status,
            crate::artifact::CampaignStatusV1::Incomplete
        );
        let validation = artifact.analysis.validation.unwrap();
        assert!(!validation.verified);
        assert_eq!(
            validation.missing[&crate::artifact::SignalFamilyV1::Regions]
                .to_bitmap()
                .unwrap(),
            bitmap(&[2])
        );
        assert_eq!(
            collector.events(),
            ["instrument", "observe", "validate_coverage"]
        );
        assert!(
            !temp
                .path()
                .join("target/testsweeper/portfolio-exact.json")
                .exists()
        );
    }

    #[test]
    fn run_rejects_uncertified_exact_even_with_stale_override() {
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let manifest_path = temp.path().join("target/testsweeper/portfolio-exact.json");
        std::fs::create_dir_all(manifest_path.parent().unwrap()).unwrap();
        std::fs::write(
            &manifest_path,
            serde_json::to_vec(&super::PortfolioManifest {
                schema_major: 1,
                campaign_id: "campaign-failed".to_owned(),
                campaign_fingerprint: "stale-fingerprint".to_owned(),
                portfolio_name: crate::model::PortfolioName::Exact,
                validation_status: "validation_failed".to_owned(),
                fingerprint_inputs: None,
                tests: vec![test_key("fixture", "covers_shared")],
                filterset: None,
                all_observed_tests: Vec::new(),
            })
            .unwrap(),
        )
        .unwrap();
        let runner = FakeRunner::default();

        let error = run_portfolio(
            &runner,
            RunPortfolioRequest {
                manifest_path,
                workspace_manifest_path: temp.path().join("Cargo.toml"),
                cwd: temp.path().to_path_buf(),
                work_dir: temp.path().join("target/testsweeper"),
                cargo_args: Vec::new(),
                allow_stale: true,
                known_only: false,
            },
        )
        .unwrap_err();

        assert!(matches!(error, WorkflowError::UncertifiedPortfolio));
        assert!(runner.commands.lock().unwrap().is_empty());
    }

    #[test]
    fn run_accepts_unchanged_portfolio_with_campaign_fingerprint_inputs() {
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let store_path = temp.path().join("cache.sqlite");
        let runner = FakeRunner::default();
        let collector = FakeCollector::new(CollectionStatus::Complete);
        let mut request = AnalyzeRequest::for_workspace(temp.path().join("Cargo.toml"));
        let fingerprint_input = request
            .fingerprint_input(request.injected_doctor.as_ref().unwrap())
            .unwrap();
        request.injected_fingerprints =
            Some(crate::store::compute_fingerprints(&fingerprint_input).unwrap());

        {
            let mut store = Store::open(store_path).unwrap();
            AnalyzeWorkflow::new(&runner, &mut store, &collector)
                .run(request)
                .unwrap();
        }

        let result = run_portfolio(
            &runner,
            RunPortfolioRequest {
                manifest_path: temp.path().join("target/testsweeper/portfolio-exact.json"),
                workspace_manifest_path: temp.path().join("Cargo.toml"),
                cwd: temp.path().to_path_buf(),
                work_dir: temp.path().join("target/testsweeper"),
                cargo_args: Vec::new(),
                allow_stale: false,
                known_only: false,
            },
        );

        assert!(
            result.is_ok(),
            "unchanged portfolio was rejected: {result:?}"
        );
    }

    #[test]
    fn run_filter_includes_tests_new_since_analyze_by_default() {
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let store_path = temp.path().join("cache.sqlite");
        let runner = FakeRunner::default();
        let collector = FakeCollector::new(CollectionStatus::Complete);
        let mut request = AnalyzeRequest::for_workspace(temp.path().join("Cargo.toml"));
        let fingerprint_input = request
            .fingerprint_input(request.injected_doctor.as_ref().unwrap())
            .unwrap();
        request.injected_fingerprints =
            Some(crate::store::compute_fingerprints(&fingerprint_input).unwrap());

        {
            let mut store = Store::open(&store_path).unwrap();
            AnalyzeWorkflow::new(&runner, &mut store, &collector)
                .run(request)
                .unwrap();
        }

        // AnalyzeWorkflow's own internal passes (baseline, per-test collection)
        // already write their own testsweeper-<uuid>.toml files into this same
        // directory -- snapshot what's there *before* run_portfolio, so the
        // file this test inspects afterward is unambiguously the one
        // write_portfolio_tool_config just wrote, not a leftover from analyze.
        let work_dir = temp.path().join("target/testsweeper");
        let before: std::collections::BTreeSet<_> = std::fs::read_dir(&work_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name())
            .collect();

        let result = run_portfolio(
            &runner,
            RunPortfolioRequest {
                manifest_path: work_dir.join("portfolio-exact.json"),
                workspace_manifest_path: temp.path().join("Cargo.toml"),
                cwd: temp.path().to_path_buf(),
                work_dir: work_dir.clone(),
                cargo_args: Vec::new(),
                allow_stale: false,
                known_only: false,
            },
        )
        .unwrap();

        assert_eq!(result.new_test_inclusion, super::NewTestInclusion::Active);
        // The generated nextest profile TOML is the actual thing nextest reads;
        // assert on its content directly rather than trusting the enum alone.
        let generated_toml = std::fs::read_dir(&work_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("testsweeper-")
                    && !before.contains(&entry.file_name())
            })
            .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
            .expect("write_portfolio_tool_config must have written a new profile TOML");
        assert!(
            generated_toml.contains("not ("),
            "the generated filter must include the negated observed-set clause: {generated_toml}"
        );
    }

    #[test]
    fn known_only_restores_the_exact_portfolio_filter() {
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let store_path = temp.path().join("cache.sqlite");
        let runner = FakeRunner::default();
        let collector = FakeCollector::new(CollectionStatus::Complete);
        let mut request = AnalyzeRequest::for_workspace(temp.path().join("Cargo.toml"));
        let fingerprint_input = request
            .fingerprint_input(request.injected_doctor.as_ref().unwrap())
            .unwrap();
        request.injected_fingerprints =
            Some(crate::store::compute_fingerprints(&fingerprint_input).unwrap());

        {
            let mut store = Store::open(&store_path).unwrap();
            AnalyzeWorkflow::new(&runner, &mut store, &collector)
                .run(request)
                .unwrap();
        }

        let work_dir = temp.path().join("target/testsweeper");
        let before: std::collections::BTreeSet<_> = std::fs::read_dir(&work_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name())
            .collect();

        let result = run_portfolio(
            &runner,
            RunPortfolioRequest {
                manifest_path: work_dir.join("portfolio-exact.json"),
                workspace_manifest_path: temp.path().join("Cargo.toml"),
                cwd: temp.path().to_path_buf(),
                work_dir: work_dir.clone(),
                cargo_args: Vec::new(),
                allow_stale: false,
                known_only: true,
            },
        )
        .unwrap();

        assert_eq!(result.new_test_inclusion, super::NewTestInclusion::Disabled);
        let generated_toml = std::fs::read_dir(&work_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("testsweeper-")
                    && !before.contains(&entry.file_name())
            })
            .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
            .unwrap();
        assert!(
            !generated_toml.contains("not ("),
            "--known-only must produce exactly today's portfolio-only filter: {generated_toml}"
        );
    }

    #[test]
    fn an_old_manifest_without_all_observed_tests_falls_back_gracefully() {
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let work_dir = temp.path().join("target/testsweeper");
        std::fs::create_dir_all(&work_dir).unwrap();
        // A manifest written before this feature existed: no all_observed_tests
        // key at all (not even an empty array), matching a real pre-existing
        // file on disk rather than one already round-tripped through today's
        // writer.
        std::fs::write(
            work_dir.join("portfolio-exact.json"),
            serde_json::json!({
                "schema_major": 1,
                "campaign_id": "campaign-old",
                "campaign_fingerprint": "fp-old",
                "portfolio_name": "exact",
                "validation_status": "verified",
                "tests": [],
            })
            .to_string(),
        )
        .unwrap();

        let result = run_portfolio(
            &FakeRunner::default(),
            RunPortfolioRequest {
                manifest_path: work_dir.join("portfolio-exact.json"),
                workspace_manifest_path: temp.path().join("Cargo.toml"),
                cwd: temp.path().to_path_buf(),
                work_dir: work_dir.clone(),
                cargo_args: Vec::new(),
                allow_stale: true,
                known_only: false,
            },
        )
        .unwrap();

        assert_eq!(
            result.new_test_inclusion,
            super::NewTestInclusion::ManifestPredatesFeature
        );
    }

    #[test]
    fn report_regeneration_keeps_verified_validation_and_runnable_manifests() {
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let store_path = temp.path().join("cache.sqlite");
        let runner = FakeRunner::default();
        let collector = FakeCollector::new(CollectionStatus::Complete);
        let mut request = AnalyzeRequest::for_workspace(temp.path().join("Cargo.toml"));
        let fingerprint_input = request
            .fingerprint_input(request.injected_doctor.as_ref().unwrap())
            .unwrap();
        request.injected_fingerprints =
            Some(crate::store::compute_fingerprints(&fingerprint_input).unwrap());

        let original_validation = {
            let mut store = Store::open(&store_path).unwrap();
            let artifact = AnalyzeWorkflow::new(&runner, &mut store, &collector)
                .run(request)
                .unwrap();
            artifact.analysis.validation.unwrap()
        };

        std::fs::remove_file(temp.path().join("target/testsweeper/artifact.json")).unwrap();
        std::fs::remove_file(temp.path().join("target/testsweeper/portfolio-exact.json")).unwrap();

        {
            let store = Store::open(&store_path).unwrap();
            report(&store, None).unwrap();
        }

        let regenerated: crate::artifact::ArtifactEnvelope = serde_json::from_slice(
            &std::fs::read(temp.path().join("target/testsweeper/artifact.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            regenerated.analysis.validation.as_ref(),
            Some(&original_validation)
        );
        assert!(regenerated.analysis.portfolios[0].verified);
        assert!(temp.path().join("target/testsweeper/index.html").is_file());

        let result = run_portfolio(
            &runner,
            RunPortfolioRequest {
                manifest_path: temp.path().join("target/testsweeper/portfolio-exact.json"),
                workspace_manifest_path: temp.path().join("Cargo.toml"),
                cwd: temp.path().to_path_buf(),
                work_dir: temp.path().join("target/testsweeper"),
                cargo_args: Vec::new(),
                allow_stale: false,
                known_only: false,
            },
        );

        assert!(
            result.is_ok(),
            "regenerated portfolio was rejected: {result:?}"
        );
    }

    #[test]
    fn renderer_failure_preserves_complete_campaign_and_records_a_diagnostic() {
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let report_path = temp.path().join("target/testsweeper/index.html");
        std::fs::create_dir_all(&report_path).unwrap();
        let store_path = temp.path().join("cache.sqlite");
        let runner = FakeRunner::default();
        let collector = FakeCollector::new(CollectionStatus::Complete);
        let mut store = Store::open(&store_path).unwrap();

        let artifact = AnalyzeWorkflow::new(&runner, &mut store, &collector)
            .run(AnalyzeRequest::for_workspace(
                temp.path().join("Cargo.toml"),
            ))
            .unwrap();

        assert_eq!(
            artifact.analysis.campaign.status,
            crate::artifact::CampaignStatusV1::Complete
        );
        assert!(artifact.analysis.diagnostics.iter().any(|diagnostic| {
            diagnostic.phase == crate::artifact::CampaignPhaseV1::Render
                && diagnostic.code == "report_render_failed"
        }));
        let stored = store
            .load_campaign(&crate::model::CampaignId(
                artifact.analysis.campaign.id.clone(),
            ))
            .unwrap();
        assert_eq!(
            stored.campaign.status,
            crate::model::CampaignStatus::Complete
        );

        std::fs::remove_dir(&report_path).unwrap();
        report(
            &store,
            Some(crate::model::CampaignId(artifact.analysis.campaign.id)),
        )
        .unwrap();
        assert!(report_path.is_file());
    }

    #[test]
    fn run_rejects_changed_installed_tool_version_unless_stale_is_allowed() {
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let store_path = temp.path().join("cache.sqlite");
        let collector = FakeCollector::new(CollectionStatus::Complete);
        let mut request = AnalyzeRequest::for_workspace(temp.path().join("Cargo.toml"));
        let fingerprint_input = request
            .fingerprint_input(request.injected_doctor.as_ref().unwrap())
            .unwrap();
        request.injected_fingerprints =
            Some(crate::store::compute_fingerprints(&fingerprint_input).unwrap());

        {
            let runner = FakeRunner::default();
            let mut store = Store::open(store_path).unwrap();
            AnalyzeWorkflow::new(&runner, &mut store, &collector)
                .run(request)
                .unwrap();
        }

        let run_request = || RunPortfolioRequest {
            manifest_path: temp.path().join("target/testsweeper/portfolio-exact.json"),
            workspace_manifest_path: temp.path().join("Cargo.toml"),
            cwd: temp.path().to_path_buf(),
            work_dir: temp.path().join("target/testsweeper"),
            cargo_args: Vec::new(),
            allow_stale: false,
            known_only: false,
        };

        for runner in [
            FakeRunner {
                rustc_version: "rustc 2.0".to_owned(),
                ..FakeRunner::default()
            },
            FakeRunner {
                nextest_version: "nextest 2.0".to_owned(),
                ..FakeRunner::default()
            },
            FakeRunner {
                llvm_cov_version: "llvm-cov 2.0".to_owned(),
                ..FakeRunner::default()
            },
        ] {
            let error = run_portfolio(&runner, run_request()).unwrap_err();
            assert!(matches!(error, WorkflowError::StalePortfolio));
        }

        let runner = FakeRunner {
            rustc_version: "rustc 2.0".to_owned(),
            ..FakeRunner::default()
        };
        let result = run_portfolio(
            &runner,
            RunPortfolioRequest {
                allow_stale: true,
                ..run_request()
            },
        );
        assert!(result.is_ok(), "stale override was rejected: {result:?}");
    }

    #[test]
    fn workflow_error_persists_incomplete_validate_artifact_and_diagnostic() {
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let store_path = temp.path().join("cache.sqlite");
        let runner = FakeRunner {
            fail_nextest: true,
            ..FakeRunner::default()
        };
        let collector = FakeCollector::new(CollectionStatus::Complete);

        let campaign_id = {
            let mut store = Store::open(&store_path).unwrap();
            let mut workflow = AnalyzeWorkflow::new(&runner, &mut store, &collector);
            let request = AnalyzeRequest::for_workspace(temp.path().join("Cargo.toml"));
            let error = workflow.run(request.clone()).unwrap_err();
            assert!(matches!(error, WorkflowError::PortfolioFailed { .. }));
            drop(workflow);
            store
                .begin_or_resume(
                    &request.seed(request.injected_fingerprints.as_ref().unwrap()),
                    crate::store::RefreshMode::Reuse,
                )
                .unwrap()
                .id
        };

        let stored = Store::open(&store_path)
            .unwrap()
            .load_campaign(&campaign_id)
            .unwrap();
        assert_eq!(stored.campaign.phase, crate::model::CampaignPhase::Validate);
        assert_eq!(
            stored.campaign.status,
            crate::model::CampaignStatus::Incomplete
        );
        let artifact: crate::artifact::ArtifactEnvelope = serde_json::from_slice(
            &std::fs::read(temp.path().join("target/testsweeper/artifact.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(artifact.analysis.diagnostics.len(), 1);
        assert_eq!(artifact.analysis.diagnostics[0].code, "workflow_error");
        assert_eq!(
            artifact.analysis.diagnostics[0].phase,
            crate::artifact::CampaignPhaseV1::Validate
        );
    }

    #[test]
    fn fake_workflow_runs_phases_writes_artifact_and_resumes_campaign_id() {
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let store_path = temp.path().join("cache.sqlite");
        let runner = FakeRunner::default();
        let collector = FakeCollector::new(CollectionStatus::Complete);

        let first_id = {
            let mut store = Store::open(&store_path).unwrap();
            let mut workflow = AnalyzeWorkflow::new(&runner, &mut store, &collector);
            let artifact = workflow
                .run(AnalyzeRequest::for_workspace(
                    temp.path().join("Cargo.toml"),
                ))
                .unwrap();
            assert!(
                temp.path()
                    .join("target/testsweeper/artifact.json")
                    .is_file()
            );
            assert_eq!(artifact.analysis.baseline_wall_time_ms, Some(30));
            assert_eq!(
                workflow.phase_events(),
                &[
                    "doctor",
                    "discover",
                    "fingerprint",
                    "baseline",
                    "instrument",
                    "observe",
                    "optimize",
                    "validate",
                    "render",
                ]
            );
            artifact.analysis.campaign.id
        };

        {
            let mut store = Store::open(&store_path).unwrap();
            let mut workflow = AnalyzeWorkflow::new(&runner, &mut store, &collector);
            let artifact = workflow
                .run(AnalyzeRequest::for_workspace(
                    temp.path().join("Cargo.toml"),
                ))
                .unwrap();
            assert_eq!(artifact.analysis.campaign.id, first_id);
        }
    }

    #[test]
    fn reusable_complete_campaign_returns_persisted_result_without_commands_until_refresh() {
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let store_path = temp.path().join("cache.sqlite");
        let first = {
            let runner = FakeRunner::default();
            let collector = FakeCollector::new(CollectionStatus::Complete);
            let mut store = Store::open(&store_path).unwrap();
            AnalyzeWorkflow::new(&runner, &mut store, &collector)
                .run(AnalyzeRequest::for_workspace(
                    temp.path().join("Cargo.toml"),
                ))
                .unwrap()
        };

        let reuse_runner = FakeRunner::default();
        let reuse_collector =
            FakeCollector::with_validation_signals(CollectionStatus::Incomplete, BTreeMap::new());
        let reused = {
            let mut store = Store::open(&store_path).unwrap();
            AnalyzeWorkflow::new(&reuse_runner, &mut store, &reuse_collector)
                .run(AnalyzeRequest::for_workspace(
                    temp.path().join("Cargo.toml"),
                ))
                .unwrap()
        };

        assert_eq!(reused, first);
        assert!(reuse_runner.commands.lock().unwrap().is_empty());
        assert!(reuse_collector.events().is_empty());

        let refresh_runner = FakeRunner::default();
        let refresh_collector = FakeCollector::new(CollectionStatus::Complete);
        let mut refresh_request = AnalyzeRequest::for_workspace(temp.path().join("Cargo.toml"));
        refresh_request.refresh_mode = crate::store::RefreshMode::Refresh;
        let refreshed = {
            let mut store = Store::open(&store_path).unwrap();
            AnalyzeWorkflow::new(&refresh_runner, &mut store, &refresh_collector)
                .run(refresh_request)
                .unwrap()
        };

        assert_ne!(refreshed.analysis.campaign.id, first.analysis.campaign.id);
        assert!(!refresh_runner.commands.lock().unwrap().is_empty());
        assert!(!refresh_collector.events().is_empty());
    }

    #[test]
    fn exact_validation_reports_missing_and_unexpected_element_ids() {
        let expected = BTreeMap::from([
            (SignalFamily::Regions, bitmap(&[1, 2, 3])),
            (SignalFamily::Branches, bitmap(&[10])),
        ]);
        let observed = BTreeMap::from([
            (SignalFamily::Regions, bitmap(&[2, 3, 4])),
            (SignalFamily::Branches, bitmap(&[10])),
        ]);

        let validation = validate_exact(&expected, &observed);

        assert!(!validation.verified);
        assert_eq!(validation.missing[&SignalFamily::Regions], bitmap(&[1]));
        assert_eq!(validation.unexpected[&SignalFamily::Regions], bitmap(&[4]));
        assert!(validation.missing[&SignalFamily::Branches].is_empty());
        assert!(validation.unexpected[&SignalFamily::Branches].is_empty());
    }

    #[test]
    fn mutate_scores_only_the_tests_whose_own_coverage_reaches_each_mutant() {
        let temp = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        write_mutable_workspace(temp.path());
        let campaign_id = complete_fake_campaign(temp.path());
        let runner = MutateFakeRunner::new(vec!["covers_shared".to_owned()]);
        let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();

        let summary = run_mutate(
            &runner,
            &mut store,
            mutate_request(temp.path(), scratch.path(), true, false),
        )
        .unwrap();

        assert_eq!(
            summary,
            super::MutateSummary {
                mutants_generated: 2, // the third generated mutant covers no bucket span
                mutants_tested: 2,
                mutants_dropped_by_budget: 0,
                mutants_unviable: 0,
                pairs_not_discovered: 0,
                first_build_failure_stderr: None,
                campaign_id: campaign_id.clone(),
            }
        );

        let results = store.mutant_results(&campaign_id).unwrap();
        assert_eq!(
            results,
            vec![
                (
                    "line-1".to_owned(),
                    test_key("fixture", "covers_shared"),
                    crate::store::MutantOutcome::Killed
                ),
                (
                    "line-1".to_owned(),
                    test_key("fixture", "covers_unique"),
                    crate::store::MutantOutcome::Survived
                ),
                // Only `covers_unique` covers line 3, so it is the only test
                // the line-3 mutant is applicable to -- the bucket-wide span
                // union would have wrongly counted `covers_shared` too.
                (
                    "line-3".to_owned(),
                    test_key("fixture", "covers_unique"),
                    crate::store::MutantOutcome::Survived
                ),
            ]
        );
        assert_eq!(
            crate::optimize::quality_scores(&results),
            BTreeMap::from([
                (test_key("fixture", "covers_shared"), 1.0),
                (test_key("fixture", "covers_unique"), 0.0),
            ])
        );

        // Quality cannot change the Exact selection here (`covers_unique`
        // alone covers the whole universe), so the campaign's certification
        // still describes exactly the set that was validated and must survive
        // re-persisting. The opposite case is
        // `a_quality_driven_change_of_the_exact_selection_drops_the_stale_certification`.
        let work_dir = temp.path().join("target/testsweeper");
        let artifact: crate::artifact::ArtifactEnvelope =
            serde_json::from_slice(&std::fs::read(work_dir.join("artifact.json")).unwrap())
                .unwrap();
        assert_eq!(
            exact_selection(&artifact),
            vec!["covers_unique".to_owned()],
            "this case's Exact selection is unchanged by mutation quality"
        );
        assert!(artifact.analysis.validation.as_ref().unwrap().verified);
        assert!(
            artifact
                .analysis
                .portfolios
                .iter()
                .find(|portfolio| portfolio.name == crate::artifact::PortfolioNameV1::Exact)
                .unwrap()
                .verified
        );
        assert!(work_dir.join("portfolio-exact.json").is_file());
        // The stored report state -- what `report` re-renders from -- keeps
        // both the validation and the portfolio fingerprint inputs.
        let stored = store.load_campaign(&campaign_id).unwrap();
        let (envelope, fingerprint_inputs) = load_report_state(&stored.metadata).unwrap().unwrap();
        assert!(envelope.analysis.validation.unwrap().verified);
        assert!(fingerprint_inputs.is_some());

        // The persisted artifact carries the per-test kill rates and
        // campaign-level counters the terminal/HTML reports read.
        assert_eq!(
            artifact.analysis.mutation_summary,
            Some(crate::artifact::MutationSummaryV1 {
                generated: 2,
                tested: 2,
                dropped_by_budget: 0,
            })
        );
        let quality_by_name: BTreeMap<String, Option<f64>> = artifact
            .analysis
            .tests
            .iter()
            .map(|test| (test.key.name.clone(), test.mutation_quality))
            .collect();
        assert_eq!(quality_by_name["covers_shared"], Some(1.0));
        assert_eq!(quality_by_name["covers_unique"], Some(0.0));
    }

    #[test]
    fn mutate_without_include_mandatory_scores_only_the_ambiguous_middle() {
        let temp = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        write_mutable_workspace(temp.path());
        let campaign_id = complete_fake_campaign(temp.path());
        let runner = MutateFakeRunner::new(vec!["covers_shared".to_owned()]);
        let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();

        let summary = run_mutate(
            &runner,
            &mut store,
            mutate_request(temp.path(), scratch.path(), false, false),
        )
        .unwrap();

        // `covers_unique` is mandatory, so without --include-mandatory it is
        // outside the bucket: only the line-1 mutant its coverage shares with
        // `covers_shared` is in scope, and only `covers_shared` is scored.
        assert_eq!(summary.mutants_generated, 1);
        assert_eq!(summary.mutants_tested, 1);
        let results = store.mutant_results(&campaign_id).unwrap();
        assert_eq!(
            results
                .iter()
                .map(|(_, key, _)| key.name.clone())
                .collect::<Vec<_>>(),
            vec!["covers_shared".to_owned()]
        );
    }

    #[test]
    fn mutate_resumes_completed_pairs_and_refresh_regenerates_everything() {
        let temp = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        write_mutable_workspace(temp.path());
        let campaign_id = complete_fake_campaign(temp.path());
        let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();
        run_mutate(
            &MutateFakeRunner::new(vec!["covers_shared".to_owned()]),
            &mut store,
            mutate_request(temp.path(), scratch.path(), true, false),
        )
        .unwrap();

        let resumed_runner = MutateFakeRunner::new(vec!["covers_shared".to_owned()]);
        let resumed = run_mutate(
            &resumed_runner,
            &mut store,
            mutate_request(temp.path(), scratch.path(), true, false),
        )
        .unwrap();

        assert_eq!(resumed.mutants_generated, 2, "stored mutants are reused");
        assert_eq!(resumed.mutants_tested, 0, "completed pairs are not re-run");
        let commands = resumed_runner.commands.lock().unwrap().clone();
        assert!(
            commands.is_empty(),
            "a fully-resumed run runs no commands at all: {commands:?}"
        );
        // MutateSummary.mutants_tested (just asserted above) is correctly 0
        // -- this invocation tested nothing new. The *persisted* artifact
        // describes the campaign as a whole, though, and must not regress to
        // 0 just because the most recent invocation had nothing left to do.
        let stored = store.load_campaign(&campaign_id).unwrap();
        let (envelope, _) = load_report_state(&stored.metadata).unwrap().unwrap();
        assert_eq!(
            envelope.analysis.mutation_summary.unwrap().tested,
            2,
            "the persisted summary must reflect the campaign's full history, \
             not just this invocation's (empty) delta"
        );

        let refresh_runner = MutateFakeRunner::new(vec!["covers_unique".to_owned()]);
        let refreshed = run_mutate(
            &refresh_runner,
            &mut store,
            mutate_request(temp.path(), scratch.path(), true, true),
        )
        .unwrap();

        assert_eq!(refreshed.mutants_tested, 2, "--refresh re-tests everything");
        let commands = refresh_runner.commands.lock().unwrap().clone();
        assert!(
            commands
                .iter()
                .any(|command| command.starts_with("cargo mutants --list")),
            "--refresh re-lists mutants: {commands:?}"
        );
        // The refreshed outcomes replaced the earlier ones rather than
        // accumulating alongside them.
        assert_eq!(
            crate::optimize::quality_scores(&store.mutant_results(&campaign_id).unwrap()),
            BTreeMap::from([
                (test_key("fixture", "covers_shared"), 0.0),
                (test_key("fixture", "covers_unique"), 1.0),
            ])
        );
    }

    #[test]
    fn a_quality_driven_change_of_the_exact_selection_drops_the_stale_certification() {
        // Mutation quality is a tie-break inside `build_exact`'s greedy
        // selection, so it can swap Exact for a different, coverage-equivalent
        // set. That set was never run and verified together, so its
        // certification must not be inherited from the set `analyze` actually
        // validated.
        let temp = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        write_four_region_workspace(temp.path());
        let campaign_id = complete_four_test_campaign(temp.path());
        let before: crate::artifact::ArtifactEnvelope = serde_json::from_slice(
            &std::fs::read(temp.path().join("target/testsweeper/artifact.json")).unwrap(),
        )
        .unwrap();
        let selected_by_analyze = exact_selection(&before);
        assert!(before.analysis.validation.as_ref().unwrap().verified);

        let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();
        let mut runner = MutateFakeRunner::new(vec!["t2".to_owned()]);
        runner.mutants_json = FOUR_REGION_MUTANTS_JSON.to_owned();
        run_mutate(
            &runner,
            &mut store,
            mutate_request(temp.path(), scratch.path(), false, false),
        )
        .unwrap();

        // t2 kills every mutant it is applicable to; t1 and t3 kill none.
        assert_eq!(
            crate::optimize::quality_scores(&store.mutant_results(&campaign_id).unwrap())
                .get(&test_key("fixture", "t2")),
            Some(&1.0)
        );
        let after: crate::artifact::ArtifactEnvelope = serde_json::from_slice(
            &std::fs::read(temp.path().join("target/testsweeper/artifact.json")).unwrap(),
        )
        .unwrap();
        assert_ne!(
            exact_selection(&after),
            selected_by_analyze,
            "this fixture exists to make quality change the Exact selection"
        );
        assert!(
            after.analysis.validation.is_none(),
            "an Exact set that was never validated must not inherit a certification"
        );
        assert!(
            !after
                .analysis
                .portfolios
                .iter()
                .find(|portfolio| portfolio.name == crate::artifact::PortfolioNameV1::Exact)
                .unwrap()
                .verified
        );
        assert!(
            !temp
                .path()
                .join("target/testsweeper/portfolio-exact.json")
                .exists(),
            "the runnable Exact manifest must be withdrawn until analyze re-validates"
        );
    }

    #[test]
    fn run_mutate_never_writes_to_the_real_source_tree() {
        // Every other test overrides `scratch_root`; this one deliberately
        // uses the production path (`mutate_scratch_root`) so the global
        // "never mutate the user's sources" constraint is proven on the real
        // code path, not a test-only one.
        let temp = tempdir().unwrap();
        write_mutable_workspace(temp.path());
        complete_fake_campaign(temp.path());
        let before = source_tree_digest(temp.path());
        let runner = MutateFakeRunner::new(vec!["covers_shared".to_owned()]);
        let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();
        let request = super::MutateRequest::from_cwd(None, 300, true, false, temp.path()).unwrap();
        let scratch_root = request.scratch_root.clone();

        let summary = run_mutate(&runner, &mut store, request).unwrap();

        assert!(
            summary.mutants_tested > 0,
            "the mutants really were applied"
        );
        assert_eq!(
            source_tree_digest(temp.path()),
            before,
            "run_mutate must leave the real source tree byte-identical"
        );
        assert!(scratch_root.starts_with(std::env::temp_dir()));
        assert!(
            scratch_root.join("src/lib.rs").is_file(),
            "the mutating happened somewhere -- in the scratch copy"
        );
        // The scratch copy is intentionally long-lived (see
        // `mutate_scratch_root`), so this test cleans up after itself.
        std::fs::remove_dir_all(&scratch_root).unwrap();
    }

    #[test]
    fn live_source_identity_changes_when_workspace_files_change() {
        // Pins the fix for a real staleness bug: prepare_or_reuse's identity
        // must reflect the *current* source tree, not a value that stays
        // fixed for the campaign's whole lifetime. If it didn't, a second
        // `mutate` run after editing the source between invocations would
        // silently reuse a scratch copy holding the earlier edit's bytes.
        let temp = tempdir().unwrap();
        write_minimal_workspace(temp.path());
        let identity_before = compute_fingerprints(&FingerprintInput {
            files: vec![temp.path().join("Cargo.toml")],
            cargo_args: Vec::new(),
            environment: BTreeMap::new(),
            tool_versions: BTreeMap::new(),
            coverage_options: BTreeMap::new(),
        })
        .unwrap()
        .semantic;

        std::fs::write(
            temp.path().join("src/lib.rs"),
            "pub fn fixture() -> bool { false }\n",
        )
        .unwrap();
        let identity_after = compute_fingerprints(&FingerprintInput {
            files: vec![temp.path().join("Cargo.toml")],
            cargo_args: Vec::new(),
            environment: BTreeMap::new(),
            tool_versions: BTreeMap::new(),
            coverage_options: BTreeMap::new(),
        })
        .unwrap()
        .semantic;

        assert_ne!(
            identity_before, identity_after,
            "editing a workspace source file must change the identity used to \
             decide whether run_mutate's scratch copy can be reused"
        );

        // Re-running the identical computation on the unchanged tree must be
        // stable, or every mutate invocation would treat its own prior
        // scratch copy as stale and pay a needless full re-copy.
        let identity_after_again = compute_fingerprints(&FingerprintInput {
            files: vec![temp.path().join("Cargo.toml")],
            cargo_args: Vec::new(),
            environment: BTreeMap::new(),
            tool_versions: BTreeMap::new(),
            coverage_options: BTreeMap::new(),
        })
        .unwrap()
        .semantic;
        assert_eq!(identity_after, identity_after_again);
    }

    #[test]
    fn pairs_whose_tests_are_not_discovered_are_counted_rather_than_silently_skipped() {
        let temp = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        write_mutable_workspace(temp.path());
        let campaign_id = complete_fake_campaign(temp.path());
        let mut runner = MutateFakeRunner::new(vec!["covers_shared".to_owned()]);
        runner.discover_nothing = true;
        let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();

        let summary = run_mutate(
            &runner,
            &mut store,
            mutate_request(temp.path(), scratch.path(), true, false),
        )
        .unwrap();

        // Without the counter this is indistinguishable from a healthy,
        // fully-resumed run that had nothing left to do.
        assert_eq!(summary.mutants_tested, 0);
        assert_eq!(summary.pairs_not_discovered, 3);
        assert!(store.mutant_results(&campaign_id).unwrap().is_empty());
    }

    #[test]
    fn budget_drops_are_reported_on_the_first_run_and_on_every_resumed_run() {
        let temp = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        write_mutable_workspace(temp.path());
        complete_fake_campaign(temp.path());
        let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();
        let mut request = mutate_request(temp.path(), scratch.path(), true, false);
        request.mutants_budget = 1;

        let summary = run_mutate(
            &MutateFakeRunner::new(Vec::new()),
            &mut store,
            request.clone(),
        )
        .unwrap();

        assert_eq!(summary.mutants_generated, 1);
        assert_eq!(summary.mutants_dropped_by_budget, 1);

        // A resumed run never re-lists, so the drop count has to come from
        // what the first run recorded -- reporting 0 would be silent
        // truncation.
        let resumed = run_mutate(&MutateFakeRunner::new(Vec::new()), &mut store, request).unwrap();

        assert_eq!(resumed.mutants_dropped_by_budget, 1);
    }

    #[test]
    fn mutants_that_do_not_compile_are_skipped_rather_than_failing_the_run() {
        let temp = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        write_mutable_workspace(temp.path());
        let campaign_id = complete_fake_campaign(temp.path());
        let mut runner = MutateFakeRunner::new(Vec::new());
        runner.build_succeeds = false;
        let mut store = Store::open(temp.path().join("cache.sqlite")).unwrap();

        let summary = run_mutate(
            &runner,
            &mut store,
            mutate_request(temp.path(), scratch.path(), true, false),
        )
        .unwrap();

        assert_eq!(summary.mutants_unviable, 2);
        assert_eq!(summary.mutants_tested, 0);
        assert!(store.mutant_results(&campaign_id).unwrap().is_empty());
        // Every attempted mutant failing to build is a systemic-problem
        // signal (see the CLI's warning in src/lib.rs), not an ordinary
        // per-mutant outcome -- the first failure's stderr must survive so
        // it's actually diagnosable, not silently discarded.
        assert_eq!(
            summary.first_build_failure_stderr.as_deref(),
            Some("error[E0308]: simulated build failure")
        );
    }

    #[test]
    fn mutate_refuses_an_incomplete_campaign() {
        let temp = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        write_mutable_workspace(temp.path());
        let store_path = temp.path().join("cache.sqlite");
        {
            let runner = FakeRunner::default();
            let collector = FakeCollector::new(CollectionStatus::Complete);
            let mut store = Store::open(&store_path).unwrap();
            let mut request = AnalyzeRequest::for_workspace(temp.path().join("Cargo.toml"));
            request.injected_baseline.as_mut().unwrap().status = BaselineStatus::Incomplete;
            AnalyzeWorkflow::new(&runner, &mut store, &collector)
                .run(request)
                .unwrap_err();
        }
        let runner = MutateFakeRunner::new(Vec::new());
        let mut store = Store::open(&store_path).unwrap();

        let error = run_mutate(
            &runner,
            &mut store,
            mutate_request(temp.path(), scratch.path(), false, false),
        )
        .unwrap_err();

        assert!(matches!(error, WorkflowError::CampaignNotComplete(_)));
        assert!(runner.commands.lock().unwrap().is_empty());
    }

    fn mutate_request(
        cwd: &std::path::Path,
        scratch_root: &std::path::Path,
        include_mandatory: bool,
        refresh: bool,
    ) -> super::MutateRequest {
        let mut request =
            super::MutateRequest::from_cwd(None, 300, include_mandatory, refresh, cwd).unwrap();
        // Kept inside the test's own tempdir so the run never touches the
        // shared system temp location the real CLI derives.
        request.scratch_root = scratch_root.join("mutate-scratch");
        request
    }

    /// Runs a complete fake campaign and interns the two coverage elements
    /// its observations refer to, giving element 1 a span on line 1 (covered
    /// by both tests) and element 2 a span on line 3 (covered only by
    /// `covers_unique`).
    fn complete_fake_campaign(root: &std::path::Path) -> crate::model::CampaignId {
        let runner = FakeRunner::default();
        let collector = FakeCollector::new(CollectionStatus::Complete);
        let mut store = Store::open(root.join("cache.sqlite")).unwrap();
        let artifact = AnalyzeWorkflow::new(&runner, &mut store, &collector)
            .run(AnalyzeRequest::for_workspace(root.join("Cargo.toml")))
            .unwrap();
        let id = crate::model::CampaignId(artifact.analysis.campaign.id.clone());
        let assignments = store
            .intern_elements(
                &id,
                &[signal_element_descriptor(1), signal_element_descriptor(3)],
            )
            .unwrap();
        assert_eq!(
            assignments.values().copied().collect::<Vec<_>>(),
            vec![1, 2],
            "the fake observations reference element ids 1 and 2"
        );
        id
    }

    fn signal_element_descriptor(line: u32) -> crate::model::SignalElementDescriptor {
        crate::model::SignalElementDescriptor {
            family: SignalFamily::Regions,
            canonical_key: format!("src/lib.rs:{line}:1-{line}:40#0"),
            display: BTreeMap::from([
                ("path".to_owned(), "src/lib.rs".to_owned()),
                ("start_line".to_owned(), line.to_string()),
                ("start_col".to_owned(), "1".to_owned()),
                ("end_line".to_owned(), line.to_string()),
                ("end_col".to_owned(), "40".to_owned()),
            ]),
        }
    }

    fn exact_selection(artifact: &crate::artifact::ArtifactEnvelope) -> Vec<String> {
        artifact
            .analysis
            .portfolios
            .iter()
            .find(|portfolio| portfolio.name == crate::artifact::PortfolioNameV1::Exact)
            .expect("Exact portfolio is present")
            .selected
            .iter()
            .map(|key| key.name.clone())
            .collect()
    }

    /// Digest of everything under `root` except build output and the store,
    /// so a source-tree-immutability assertion isn't defeated by the
    /// artifacts `run_mutate` legitimately writes under `target/`.
    fn source_tree_digest(root: &std::path::Path) -> BTreeMap<String, Vec<u8>> {
        walkdir::WalkDir::new(root)
            .min_depth(1)
            .sort_by_file_name()
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| {
                (
                    entry
                        .path()
                        .strip_prefix(root)
                        .unwrap()
                        .display()
                        .to_string(),
                    entry.path().to_path_buf(),
                )
            })
            .filter(|(relative, _)| {
                !relative.starts_with("target/") && !relative.starts_with("cache.sqlite")
            })
            .map(|(relative, path)| (relative, std::fs::read(path).unwrap()))
            .collect()
    }

    /// Four tests whose coverage forms two disjoint, coverage-equivalent
    /// Exact solutions ({t1,t3} and {t2,t4}) of identical cost, so which one
    /// the optimizer picks comes down purely to the tie-break -- which is
    /// where mutation quality enters.
    fn complete_four_test_campaign(root: &std::path::Path) -> crate::model::CampaignId {
        let observations = [
            ("t1", [1, 2]),
            ("t2", [2, 3]),
            ("t3", [3, 4]),
            ("t4", [1, 4]),
        ]
        .into_iter()
        .map(|(name, regions)| TestObservation {
            key: test_key("fixture", name),
            outcome: Outcome::Passed,
            duration_ms: 5,
            instrumented_duration_ms: Some(5),
            signals: BTreeMap::from([(SignalFamily::Regions, regions.to_vec())]),
        })
        .collect();
        let runner = FakeRunner::default();
        let collector = FakeCollector::with_observations(
            observations,
            BTreeMap::from([(SignalFamily::Regions, vec![1, 2, 3, 4])]),
        );
        let mut store = Store::open(root.join("cache.sqlite")).unwrap();
        let artifact = AnalyzeWorkflow::new(&runner, &mut store, &collector)
            .run(AnalyzeRequest::for_workspace(root.join("Cargo.toml")))
            .unwrap();
        let id = crate::model::CampaignId(artifact.analysis.campaign.id.clone());
        store
            .intern_elements(&id, &[1, 3, 5, 7].map(signal_element_descriptor))
            .unwrap();
        id
    }

    fn write_four_region_workspace(root: &std::path::Path) {
        write_minimal_workspace(root);
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn a() -> bool { true }\n\
             \n\
             pub fn b() -> bool { true }\n\
             \n\
             pub fn c() -> bool { true }\n\
             \n\
             pub fn d() -> bool { true }\n",
        )
        .unwrap();
    }

    fn write_mutable_workspace(root: &std::path::Path) {
        write_minimal_workspace(root);
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn fixture() -> bool { true }\n\npub fn other() -> bool { false }\n",
        )
        .unwrap();
    }

    struct MutateFakeRunner {
        commands: Arc<Mutex<Vec<String>>>,
        killing_tests: Vec<String>,
        build_succeeds: bool,
        build_failure_stderr: String,
        mutants_json: String,
        discover_nothing: bool,
    }

    impl MutateFakeRunner {
        fn new(killing_tests: Vec<String>) -> Self {
            Self {
                commands: Arc::default(),
                killing_tests,
                build_succeeds: true,
                build_failure_stderr: "error[E0308]: simulated build failure".to_owned(),
                mutants_json: MUTANTS_LIST_JSON.to_owned(),
                discover_nothing: false,
            }
        }
    }

    impl CommandRunner for MutateFakeRunner {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, ProcessError> {
            let command = spec.display();
            self.commands.lock().unwrap().push(command.clone());
            let (status, stdout, stderr) = if command.starts_with("cargo mutants --list") {
                (0, self.mutants_json.as_bytes().to_vec(), Vec::new())
            } else if command.starts_with("cargo nextest list") {
                let catalog = if self.discover_nothing {
                    EMPTY_NEXTEST_LIST_JSON
                } else {
                    NEXTEST_LIST_JSON
                };
                (0, catalog.as_bytes().to_vec(), Vec::new())
            } else if command.starts_with("cargo build") {
                let stderr = if self.build_succeeds {
                    Vec::new()
                } else {
                    self.build_failure_stderr.as_bytes().to_vec()
                };
                (i32::from(!self.build_succeeds), Vec::new(), stderr)
            } else if command.starts_with("cargo nextest run") {
                let killed = self
                    .killing_tests
                    .iter()
                    .any(|name| command.contains(&format!(" {name} --exact")));
                // 100 is nextest's "the run completed but tests failed" exit
                // code -- the only status that means the mutant was killed.
                (if killed { 100 } else { 0 }, Vec::new(), Vec::new())
            } else {
                (0, Vec::new(), Vec::new())
            };
            Ok(CommandOutput {
                status,
                stdout,
                stderr,
                stdout_truncated: false,
                stderr_truncated: false,
            })
        }
    }

    /// Three mutants: one on line 1 (covered by both fake tests), one on
    /// line 3 (covered only by `covers_unique`), and one on line 99 that no
    /// observation covers, so span filtering must drop it.
    const MUTANTS_LIST_JSON: &str = r#"[
        {
            "name": "line-1",
            "file": "src/lib.rs",
            "genre": "FnValue",
            "span": {"start": {"line": 1, "column": 1}, "end": {"line": 1, "column": 34}},
            "diff": "--- src/lib.rs\n+++ replace fixture -> bool with false\n@@ -1 +1 @@\n-pub fn fixture() -> bool { true }\n+pub fn fixture() -> bool { false }\n"
        },
        {
            "name": "line-3",
            "file": "src/lib.rs",
            "genre": "FnValue",
            "span": {"start": {"line": 3, "column": 1}, "end": {"line": 3, "column": 33}},
            "diff": "--- src/lib.rs\n+++ replace other -> bool with true\n@@ -3 +3 @@\n-pub fn other() -> bool { false }\n+pub fn other() -> bool { true }\n"
        },
        {
            "name": "line-99",
            "file": "src/lib.rs",
            "genre": "FnValue",
            "span": {"start": {"line": 99, "column": 1}, "end": {"line": 99, "column": 10}},
            "diff": "--- src/lib.rs\n+++ never applied\n@@ -99 +99 @@\n-uncovered\n+mutated\n"
        }
    ]"#;

    const NEXTEST_LIST_JSON: &str = r#"{
        "rust-build-meta": {
            "target-directory": "/tmp/target",
            "base-output-directories": ["debug"],
            "non-test-binaries": {},
            "build-script-out-dirs": {},
            "linked-paths": [],
            "target-platforms": [],
            "target-platform": null
        },
        "test-count": 2,
        "rust-suites": {
            "fixture": {
                "package-name": "fixture",
                "binary-id": "fixture",
                "binary-name": "fixture",
                "package-id": "path+file:///workspace#fixture@0.1.0",
                "kind": "lib",
                "binary-path": "/tmp/target/debug/deps/fixture",
                "build-platform": "target",
                "cwd": "/tmp/fixture",
                "status": "listed",
                "testcases": {
                    "covers_shared": {"kind": "test", "ignored": false, "filter-match": {"status": "matches"}},
                    "covers_unique": {"kind": "test", "ignored": false, "filter-match": {"status": "matches"}},
                    "t1": {"kind": "test", "ignored": false, "filter-match": {"status": "matches"}},
                    "t2": {"kind": "test", "ignored": false, "filter-match": {"status": "matches"}},
                    "t3": {"kind": "test", "ignored": false, "filter-match": {"status": "matches"}},
                    "t4": {"kind": "test", "ignored": false, "filter-match": {"status": "matches"}}
                }
            }
        }
    }"#;

    /// Discovery that reports no tests at all -- what a manifest-path or
    /// filter mismatch looks like from `run_mutate`'s point of view.
    const EMPTY_NEXTEST_LIST_JSON: &str = r#"{
        "rust-build-meta": {
            "target-directory": "/tmp/target",
            "base-output-directories": ["debug"],
            "non-test-binaries": {},
            "build-script-out-dirs": {},
            "linked-paths": [],
            "target-platforms": [],
            "target-platform": null
        },
        "test-count": 0,
        "rust-suites": {}
    }"#;

    /// Mutants on line 3 (covered by t1 and t2) and line 5 (covered by t2 and
    /// t3) of `write_four_region_workspace`'s source.
    const FOUR_REGION_MUTANTS_JSON: &str = r#"[
        {
            "name": "line-3",
            "file": "src/lib.rs",
            "genre": "FnValue",
            "span": {"start": {"line": 3, "column": 1}, "end": {"line": 3, "column": 28}},
            "diff": "--- src/lib.rs\n+++ replace b -> bool with false\n@@ -3 +3 @@\n-pub fn b() -> bool { true }\n+pub fn b() -> bool { false }\n"
        },
        {
            "name": "line-5",
            "file": "src/lib.rs",
            "genre": "FnValue",
            "span": {"start": {"line": 5, "column": 1}, "end": {"line": 5, "column": 28}},
            "diff": "--- src/lib.rs\n+++ replace c -> bool with false\n@@ -5 +5 @@\n-pub fn c() -> bool { true }\n+pub fn c() -> bool { false }\n"
        }
    ]"#;

    struct FakeRunner {
        commands: Arc<Mutex<Vec<String>>>,
        fail_nextest: bool,
        rustc_version: String,
        nextest_version: String,
        llvm_cov_version: String,
    }

    impl Default for FakeRunner {
        fn default() -> Self {
            Self {
                commands: Arc::default(),
                fail_nextest: false,
                rustc_version: "rustc 1.0".to_owned(),
                nextest_version: "nextest 1.0".to_owned(),
                llvm_cov_version: "llvm-cov 1.0".to_owned(),
            }
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, ProcessError> {
            let command = spec.display();
            self.commands.lock().unwrap().push(command.clone());
            let stdout = match command.as_str() {
                "rustc -vV" => self.rustc_version.as_bytes().to_vec(),
                "cargo nextest --version" => self.nextest_version.as_bytes().to_vec(),
                "cargo llvm-cov --version" => self.llvm_cov_version.as_bytes().to_vec(),
                _ => Vec::new(),
            };
            Ok(CommandOutput {
                status: if self.fail_nextest { 1 } else { 0 },
                stdout,
                stderr: Vec::new(),
                stdout_truncated: false,
                stderr_truncated: false,
            })
        }
    }

    struct FakeCollector {
        status: CollectionStatus,
        events: Arc<Mutex<Vec<String>>>,
        validation_signals: BTreeMap<SignalFamily, Vec<u32>>,
        observations: Vec<TestObservation>,
    }

    impl FakeCollector {
        fn new(status: CollectionStatus) -> Self {
            Self {
                status,
                events: Arc::new(Mutex::new(Vec::new())),
                validation_signals: BTreeMap::from([(SignalFamily::Regions, vec![1, 2])]),
                observations: fake_observations(),
            }
        }

        fn with_validation_signals(
            status: CollectionStatus,
            validation_signals: BTreeMap<SignalFamily, Vec<u32>>,
        ) -> Self {
            Self {
                status,
                events: Arc::new(Mutex::new(Vec::new())),
                validation_signals,
                observations: fake_observations(),
            }
        }

        fn with_observations(
            observations: Vec<TestObservation>,
            validation_signals: BTreeMap<SignalFamily, Vec<u32>>,
        ) -> Self {
            Self {
                status: CollectionStatus::Complete,
                events: Arc::new(Mutex::new(Vec::new())),
                validation_signals,
                observations,
            }
        }

        fn events(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }
    }

    impl CollectorApi for FakeCollector {
        fn build(&self, _request: &CollectorRequest) -> Result<InstrumentedCatalog, WorkflowError> {
            self.events.lock().unwrap().push("instrument".to_owned());
            Ok(InstrumentedCatalog {
                tests: Vec::new(),
                environment: BTreeMap::new(),
                cargo_args: Vec::new(),
                cwd: std::env::current_dir().unwrap(),
            })
        }

        fn collect_remaining(
            &self,
            request: &mut CollectRequest<'_>,
        ) -> Result<CollectionSummary, WorkflowError> {
            self.events.lock().unwrap().push("observe".to_owned());
            for observation in self.observations.clone() {
                request
                    .store
                    .save_observation(&request.campaign_id, &observation)?;
            }
            let total = self.observations.len();
            Ok(CollectionSummary {
                total,
                completed: total,
                status: self.status,
            })
        }

        fn collect_validation(
            &self,
            _request: &mut crate::rust::ValidationRequest<'_>,
        ) -> Result<BTreeMap<SignalFamily, Vec<u32>>, WorkflowError> {
            self.events
                .lock()
                .unwrap()
                .push("validate_coverage".to_owned());
            Ok(self.validation_signals.clone())
        }
    }

    fn fake_observations() -> Vec<TestObservation> {
        vec![
            TestObservation {
                key: test_key("fixture", "covers_shared"),
                outcome: Outcome::Passed,
                duration_ms: 10,
                instrumented_duration_ms: Some(15),
                signals: BTreeMap::from([(SignalFamily::Regions, vec![1])]),
            },
            TestObservation {
                key: test_key("fixture", "covers_unique"),
                outcome: Outcome::Passed,
                duration_ms: 20,
                instrumented_duration_ms: Some(30),
                signals: BTreeMap::from([(SignalFamily::Regions, vec![1, 2])]),
            },
        ]
    }

    fn write_minimal_workspace(root: &std::path::Path) {
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname=\"fixture\"\nversion=\"0.1.0\"\nedition=\"2024\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("src/lib.rs"),
            "pub fn fixture() -> bool { true }\n",
        )
        .unwrap();
    }

    fn write_multi_member_workspace(root: &std::path::Path) {
        std::fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"member-a\", \"member-b\"]\nresolver = \"3\"\n",
        )
        .unwrap();
        for member in ["member-a", "member-b"] {
            std::fs::create_dir_all(root.join(member).join("src")).unwrap();
            std::fs::write(
                root.join(member).join("Cargo.toml"),
                format!(
                    "[package]\nname = \"{member}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n"
                ),
            )
            .unwrap();
            std::fs::write(
                root.join(member).join("src/lib.rs"),
                "pub fn covered() -> bool { true }\n",
            )
            .unwrap();
        }
    }

    fn bitmap(values: &[u32]) -> RoaringBitmap {
        values.iter().copied().collect()
    }
}
