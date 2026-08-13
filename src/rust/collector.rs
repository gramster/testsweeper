use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

use crate::model::{
    CampaignId, Outcome, SignalElementDescriptor, SignalFamily, TestKey, TestObservation,
};
use crate::process::{CommandOutput, CommandRunner, CommandSpec, ProcessError, StdoutCapture};
use crate::store::{Store, StoreError};

use super::baseline::{BaselineError, parse_junit};
use super::coverage_env::{
    CoverageEnvironment, CoverageEnvironmentError, env_to_os, parse_show_env,
};
use super::discovery::{
    DiscoveredTest, DiscoveryError, DiscoveryRequest, TestCatalog, discover_tests_with_environment,
};
use super::llvm_json::{CoverageFilters, CoverageParseError, parse_llvm_export};
use super::tools::{llvm_bin_dir, rustc_target_libdir};

const TOOL_NAME: &str = "testsweeper";
const TOOL_PROFILE: &str = "testsweeper";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CollectorOptions {
    pub extra_env: CoverageEnvironment,
}

#[derive(Clone, Debug)]
pub struct CollectorRequest {
    pub cargo_args: Vec<String>,
    pub cwd: PathBuf,
    pub tool_config_path: PathBuf,
    pub build_dir: PathBuf,
    pub catalog: TestCatalog,
    pub branch: bool,
}

impl CollectorRequest {
    pub fn show_env_command(&self) -> CommandSpec {
        let mut args = vec![
            "llvm-cov".to_owned(),
            "show-env".to_owned(),
            "--sh".to_owned(),
        ];
        if self.branch {
            args.push("--branch".to_owned());
        }
        cargo_command(args, &self.cwd, BTreeMap::new())
    }

    fn discovery_request(&self) -> DiscoveryRequest {
        DiscoveryRequest {
            cargo_args: self.cargo_args.clone(),
            cwd: self.cwd.clone(),
            tool_config_path: self.tool_config_path.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct InstrumentedCatalog {
    pub tests: Vec<DiscoveredTest>,
    pub environment: CoverageEnvironment,
    pub cargo_args: Vec<String>,
    pub cwd: PathBuf,
}

impl InstrumentedCatalog {
    fn as_catalog(&self) -> TestCatalog {
        TestCatalog {
            tests: self.tests.clone(),
        }
    }
}

pub struct CollectRequest<'a> {
    pub campaign_id: CampaignId,
    pub store: &'a mut Store,
    pub catalog: InstrumentedCatalog,
    pub raw_dir: PathBuf,
    pub artifact_dir: PathBuf,
    pub tool_config_dir: PathBuf,
    pub filters: CoverageFilters,
    pub families: Vec<SignalFamily>,
    pub baseline_durations: BTreeMap<TestKey, u64>,
    pub cancelled: Arc<AtomicBool>,
}

pub struct ValidationRequest<'a> {
    pub campaign_id: CampaignId,
    pub store: &'a mut Store,
    pub catalog: InstrumentedCatalog,
    pub raw_dir: PathBuf,
    pub artifact_dir: PathBuf,
    pub profile: String,
    pub tool_config_path: PathBuf,
    pub filters: CoverageFilters,
    pub families: Vec<SignalFamily>,
    /// Keys of the tests actually being validated (the selected portfolio),
    /// used to scope `llvm-cov export`'s `-object` list to just their
    /// binaries. Passing every workspace binary here would make `-object`
    /// include multiple differently-compiled copies of any source file
    /// shared across binaries (e.g. a library exercised by several test
    /// crates); `llvm-cov` cannot then correlate one profile's counters
    /// against the ambiguous, conflicting mapping data and silently
    /// reports zero coverage instead of erroring.
    pub selected: Vec<TestKey>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CollectionStatus {
    Complete,
    Incomplete,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollectionSummary {
    pub total: usize,
    pub completed: usize,
    pub status: CollectionStatus,
}

pub struct RustCollector<'a> {
    runner: &'a dyn CommandRunner,
    options: CollectorOptions,
}

impl<'a> RustCollector<'a> {
    pub fn new(runner: &'a dyn CommandRunner, options: CollectorOptions) -> Self {
        Self { runner, options }
    }

    pub fn build(&self, request: &CollectorRequest) -> Result<InstrumentedCatalog, CollectError> {
        let output = self.runner.run(&request.show_env_command())?;
        if !output.success() {
            return Err(CollectError::CommandFailed {
                command: request.show_env_command().display(),
                status: output.status,
                stdout: output.diagnostic_stdout(),
                stderr: output.diagnostic_stderr(),
            });
        }
        let mut environment = parse_show_env(&String::from_utf8(output.stdout)?)?;
        environment.extend(self.options.extra_env.clone());
        environment.insert(
            "CARGO_LLVM_COV_TARGET_DIR".to_owned(),
            request.build_dir.to_string_lossy().into_owned(),
        );
        environment.insert(
            "CARGO_LLVM_COV_BUILD_DIR".to_owned(),
            request.build_dir.to_string_lossy().into_owned(),
        );
        environment.insert(
            "CARGO_TARGET_DIR".to_owned(),
            request.build_dir.to_string_lossy().into_owned(),
        );

        let instrumented = discover_tests_with_environment(
            self.runner,
            &request.discovery_request(),
            &environment,
        )?;
        ensure_same_logical_catalog(&request.catalog, &instrumented)?;
        Ok(InstrumentedCatalog {
            tests: instrumented.tests,
            environment,
            cargo_args: request.cargo_args.clone(),
            cwd: request.cwd.clone(),
        })
    }

    pub fn collect_remaining(
        &self,
        request: &mut CollectRequest<'_>,
    ) -> Result<CollectionSummary, CollectError> {
        let mut completed = request.store.completed_keys(&request.campaign_id)?;
        let mut incomplete = false;

        for test in request.catalog.tests.clone() {
            if completed.contains(&test.key) {
                continue;
            }
            if request.cancelled.load(Ordering::SeqCst) {
                incomplete = true;
                break;
            }

            let pending = self.run_one(&test, request)?;
            if pending.outcome != Outcome::Passed {
                incomplete = true;
            }
            request
                .store
                .save_observation(&request.campaign_id, &pending)?;
            completed.insert(test.key.clone());
        }

        Ok(summary_from_store(
            request.store,
            &request.campaign_id,
            request.catalog.tests.iter().map(|test| &test.key).collect(),
            incomplete,
        )?)
    }

    pub fn collect_validation(
        &self,
        request: &mut ValidationRequest<'_>,
    ) -> Result<BTreeMap<SignalFamily, Vec<u32>>, CollectError> {
        std::fs::create_dir_all(&request.raw_dir)?;
        std::fs::create_dir_all(&request.artifact_dir)?;

        let validation_id = Uuid::now_v7().to_string();
        let attempt_dir = request.raw_dir.join(&validation_id);
        std::fs::create_dir_all(&attempt_dir)?;
        let profile_pattern = attempt_dir.join("%m-%p.profraw");
        let mut environment = env_to_os(&request.catalog.environment);
        environment.insert(
            OsString::from("LLVM_PROFILE_FILE"),
            OsString::from(profile_pattern.to_string_lossy().into_owned()),
        );
        let spec = validation_nextest_command(
            &request.catalog,
            &request.profile,
            &request.tool_config_path,
            environment,
        );
        let output = self.runner.run(&spec)?;
        if !output.success() {
            return Err(command_failed(spec, output));
        }

        let profiles = raw_profiles_for(&attempt_dir)?;
        if profiles.is_empty() {
            return Err(CollectError::MissingValidationProfiles);
        }
        let profdata_path = request
            .artifact_dir
            .join(format!("validation-{validation_id}.profdata"));
        run_profdata_merge(
            self.runner,
            &request.catalog.environment,
            &profiles,
            &profdata_path,
            &request.catalog.cwd,
        )?;
        // Scope -object to just the portfolio being validated, and export
        // one binary at a time rather than handing llvm-cov every selected
        // binary in a single call. A portfolio can span multiple binaries
        // (different test crates), and any source shared across them (a
        // library each embeds its own compiled coverage map for) would
        // otherwise put multiple, differently compiled copies of the same
        // source in front of llvm-cov at once; it cannot correlate this
        // profile's counters against the resulting ambiguous mapping data
        // and silently reports zero coverage instead of erroring. Exporting
        // per binary against the same merged profile and unioning the
        // normalized signals avoids that ambiguity entirely.
        let selected = request.selected.iter().collect::<BTreeSet<_>>();
        let mut binaries = BTreeMap::<PathBuf, DiscoveredTest>::new();
        for test in &request.catalog.tests {
            if selected.contains(&test.key) {
                binaries
                    .entry(test.binary_path.clone())
                    .or_insert_with(|| test.clone());
            }
        }
        let mut signals = BTreeMap::<SignalFamily, Vec<u32>>::new();
        for representative in binaries.into_values() {
            let exported = run_llvm_cov_export(
                self.runner,
                &request.catalog.environment,
                std::slice::from_ref(&representative),
                &profdata_path,
                &request.catalog.cwd,
            )?;
            let per_binary = normalize_and_intern(
                request.store,
                &request.campaign_id,
                &exported.stdout,
                &request.filters,
                &request.families,
            )?;
            for (family, elements) in per_binary {
                signals.entry(family).or_default().extend(elements);
            }
        }
        for elements in signals.values_mut() {
            elements.sort_unstable();
            elements.dedup();
        }
        Ok(signals)
    }

    fn run_one(
        &self,
        test: &DiscoveredTest,
        request: &mut CollectRequest<'_>,
    ) -> Result<TestObservation, CollectError> {
        std::fs::create_dir_all(&request.raw_dir)?;
        std::fs::create_dir_all(&request.artifact_dir)?;
        std::fs::create_dir_all(&request.tool_config_dir)?;

        let key_hash = test_key_hash(&test.key)?;
        let baseline_duration_ms = *request
            .baseline_durations
            .get(&test.key)
            .ok_or_else(|| CollectError::MissingBaselineTiming(Box::new(test.key.clone())))?;
        let junit_path = request.tool_config_dir.join(format!("{key_hash}.xml"));
        let tool_config_path = request.tool_config_dir.join(format!("{key_hash}.toml"));
        write_one_test_tool_config(&tool_config_path, &junit_path)?;

        let attempt_dir = request
            .raw_dir
            .join(&key_hash)
            .join(Uuid::now_v7().to_string());
        std::fs::create_dir_all(&attempt_dir)?;
        let profile_pattern = attempt_dir.join("%m-%p.profraw");
        let mut environment = env_to_os(&request.catalog.environment);
        environment.insert(
            OsString::from("LLVM_PROFILE_FILE"),
            OsString::from(profile_pattern.to_string_lossy().into_owned()),
        );

        let spec = nextest_run_command(
            &request.catalog.cargo_args,
            &request.catalog.cwd,
            &tool_config_path,
            test,
            environment,
        );
        let started = Instant::now();
        let output = self.runner.run(&spec)?;
        let instrumented_duration_ms =
            Some(started.elapsed().as_millis().try_into().unwrap_or(u64::MAX));

        let mut observation = observation_from_junit(
            &junit_path,
            &request.catalog.as_catalog(),
            test,
            baseline_duration_ms,
            instrumented_duration_ms,
        )?;

        if !output.success() {
            observation.outcome = if observation.outcome == Outcome::Passed {
                Outcome::Failed
            } else {
                observation.outcome
            };
            return Ok(observation);
        }

        if observation.outcome != Outcome::Passed {
            return Ok(observation);
        }
        // A passed test that produced no coverage profile at all is a real
        // collection failure (instrumentation didn't take effect, or the
        // process was killed before flushing) — surface it as an error
        // rather than silently saving an empty-signals observation
        // indistinguishable from a test that legitimately exercises zero
        // production code. Matches collect_validation's MissingValidationProfiles.
        let profiles = raw_profiles_for(&attempt_dir)?;
        if profiles.is_empty() {
            return Err(CollectError::MissingTestProfiles(Box::new(
                test.key.clone(),
            )));
        }

        let profdata_path = request.artifact_dir.join(format!("{key_hash}.profdata"));
        run_profdata_merge(
            self.runner,
            &request.catalog.environment,
            &profiles,
            &profdata_path,
            &request.catalog.cwd,
        )?;
        // Scope -object to just this test's own binary rather than every
        // discovered test binary in the workspace (see the matching comment
        // in collect_validation): passing them all makes llvm-cov see
        // multiple, differently compiled copies of any source file shared
        // across test binaries, and it silently reports zero coverage
        // instead of correlating this test's profile against the right one.
        let exported = run_llvm_cov_export(
            self.runner,
            &request.catalog.environment,
            std::slice::from_ref(test),
            &profdata_path,
            &request.catalog.cwd,
        )?;
        observation.signals = normalize_and_intern(
            request.store,
            &request.campaign_id,
            &exported.stdout,
            &request.filters,
            &request.families,
        )?;

        Ok(observation)
    }
}

#[derive(Debug, Error)]
pub enum CollectError {
    #[error(transparent)]
    Environment(#[from] CoverageEnvironmentError),
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),
    #[error(transparent)]
    Baseline(#[from] BaselineError),
    #[error(transparent)]
    Process(#[from] ProcessError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Coverage(#[from] CoverageParseError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Utf8(#[from] std::string::FromUtf8Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Glob(#[from] glob::PatternError),
    #[error("instrumented catalog did not match normal discovery: {0}")]
    CatalogMismatch(String),
    #[error("missing baseline timing for test {0:?}")]
    MissingBaselineTiming(Box<TestKey>),
    #[error("fresh Exact validation run produced no coverage profiles")]
    MissingValidationProfiles,
    #[error("test {0:?} passed but produced no coverage profile")]
    MissingTestProfiles(Box<TestKey>),
    #[error(
        "`{command}` exited with status {status} during coverage collection\nstdout:\n{stdout}\nstderr:\n{stderr}"
    )]
    CommandFailed {
        command: String,
        status: i32,
        stdout: String,
        stderr: String,
    },
}

fn ensure_same_logical_catalog(
    expected: &TestCatalog,
    instrumented: &TestCatalog,
) -> Result<(), CollectError> {
    let expected_keys = expected
        .tests
        .iter()
        .map(|test| &test.key)
        .collect::<Vec<_>>();
    let actual_keys = instrumented
        .tests
        .iter()
        .map(|test| &test.key)
        .collect::<Vec<_>>();
    if expected_keys == actual_keys {
        Ok(())
    } else {
        Err(CollectError::CatalogMismatch(format!(
            "expected {expected_keys:?}, got {actual_keys:?}"
        )))
    }
}

fn nextest_run_command(
    cargo_args: &[String],
    cwd: &Path,
    tool_config_path: &Path,
    test: &DiscoveredTest,
    environment: BTreeMap<OsString, OsString>,
) -> CommandSpec {
    let mut args = vec![
        "nextest".to_owned(),
        "run".to_owned(),
        "--profile".to_owned(),
        TOOL_PROFILE.to_owned(),
        "--no-fail-fast".to_owned(),
        "--tool-config-file".to_owned(),
        format!("{TOOL_NAME}:{}", tool_config_path.display()),
    ];
    args.extend(cargo_args.iter().cloned());
    args.extend(target_selectors(&test.key));
    args.push("--".to_owned());
    args.push(test.key.name.clone());
    args.push("--exact".to_owned());
    cargo_command(args, cwd, environment)
}

fn validation_nextest_command(
    catalog: &InstrumentedCatalog,
    profile: &str,
    tool_config_path: &Path,
    environment: BTreeMap<OsString, OsString>,
) -> CommandSpec {
    let mut args = vec![
        "nextest".to_owned(),
        "run".to_owned(),
        "--profile".to_owned(),
        profile.to_owned(),
        "--no-fail-fast".to_owned(),
        "--tool-config-file".to_owned(),
        format!("{TOOL_NAME}:{}", tool_config_path.display()),
    ];
    args.extend(catalog.cargo_args.iter().cloned());
    cargo_command(args, &catalog.cwd, environment)
}

fn target_selectors(key: &TestKey) -> Vec<String> {
    let mut selectors = vec!["--package".to_owned(), key.package_id.clone()];
    match key.target_kind.as_str() {
        "lib" | "proc-macro" => selectors.push("--lib".to_owned()),
        "bin" => {
            selectors.push("--bin".to_owned());
            selectors.push(key.target_name.clone());
        }
        "test" => {
            selectors.push("--test".to_owned());
            selectors.push(key.target_name.clone());
        }
        _ => {}
    }
    selectors
}

fn write_one_test_tool_config(path: &Path, junit_path: &Path) -> Result<(), std::io::Error> {
    std::fs::write(
        path,
        format!(
            "[profile.{TOOL_PROFILE}]\n\
fail-fast = false\n\
retries = 0\n\
\n\
[profile.{TOOL_PROFILE}.junit]\n\
path = {}\n\
store-success-output = false\n\
store-failure-output = true\n\
report-skipped = \"none\"\n",
            toml_string(junit_path)
        ),
    )
}

fn observation_from_junit(
    junit_path: &Path,
    catalog: &TestCatalog,
    test: &DiscoveredTest,
    baseline_duration_ms: u64,
    instrumented_duration_ms: Option<u64>,
) -> Result<TestObservation, CollectError> {
    let Ok(junit_bytes) = std::fs::read(junit_path) else {
        return Ok(TestObservation {
            key: test.key.clone(),
            outcome: Outcome::Failed,
            duration_ms: baseline_duration_ms,
            instrumented_duration_ms,
            signals: BTreeMap::new(),
        });
    };
    let parsed = parse_junit(&junit_bytes, catalog)?;
    let mut observation = parsed
        .observations
        .into_iter()
        .find(|observation| observation.key == test.key)
        .unwrap_or_else(|| TestObservation {
            key: test.key.clone(),
            outcome: Outcome::Failed,
            duration_ms: baseline_duration_ms,
            instrumented_duration_ms: None,
            signals: BTreeMap::new(),
        });
    observation.duration_ms = baseline_duration_ms;
    observation.instrumented_duration_ms = instrumented_duration_ms;
    observation.signals = BTreeMap::new();
    Ok(observation)
}

fn raw_profiles_for(attempt_dir: &Path) -> Result<Vec<PathBuf>, CollectError> {
    let pattern = attempt_dir.join("*.profraw");
    let mut profiles = glob::glob(&pattern.to_string_lossy())?
        .filter_map(Result::ok)
        .collect::<Vec<_>>();
    profiles.sort();
    Ok(profiles)
}

fn run_profdata_merge(
    runner: &dyn CommandRunner,
    environment: &CoverageEnvironment,
    profiles: &[PathBuf],
    profdata_path: &Path,
    cwd: &Path,
) -> Result<(), CollectError> {
    let program = resolve_llvm_tool(runner, environment, cwd, "LLVM_PROFDATA", "llvm-profdata")?;
    let mut args = vec!["merge".to_owned(), "-sparse".to_owned()];
    args.extend(
        profiles
            .iter()
            .map(|profile| profile.to_string_lossy().into_owned()),
    );
    args.push("-o".to_owned());
    args.push(profdata_path.to_string_lossy().into_owned());
    let spec = CommandSpec {
        program: OsString::from(program),
        args: args.into_iter().map(OsString::from).collect(),
        cwd: cwd.to_path_buf(),
        env: env_to_os(environment),
        stdout_capture: StdoutCapture::Bounded,
    };
    let output = runner.run(&spec)?;
    if output.success() {
        Ok(())
    } else {
        Err(command_failed(spec, output))
    }
}

fn run_llvm_cov_export(
    runner: &dyn CommandRunner,
    environment: &CoverageEnvironment,
    tests: &[DiscoveredTest],
    profdata_path: &Path,
    cwd: &Path,
) -> Result<CommandOutput, CollectError> {
    let program = resolve_llvm_tool(runner, environment, cwd, "LLVM_COV", "llvm-cov")?;
    let mut args = vec![
        "export".to_owned(),
        format!("-instr-profile={}", profdata_path.display()),
    ];
    let mut objects = BTreeSet::new();
    for test in tests {
        if !objects.insert(test.binary_path.clone()) {
            continue;
        }
        args.push("-object".to_owned());
        args.push(test.binary_path.to_string_lossy().into_owned());
    }
    let spec = CommandSpec {
        program: OsString::from(program),
        args: args.into_iter().map(OsString::from).collect(),
        cwd: cwd.to_path_buf(),
        env: env_to_os(environment),
        stdout_capture: StdoutCapture::Full,
    };
    let output = runner.run(&spec)?;
    if output.success() {
        Ok(output)
    } else {
        Err(command_failed(spec, output))
    }
}

fn resolve_llvm_tool(
    runner: &dyn CommandRunner,
    environment: &CoverageEnvironment,
    cwd: &Path,
    env_key: &str,
    tool: &str,
) -> Result<String, CollectError> {
    if let Some(program) = environment.get(env_key) {
        return Ok(program.clone());
    }

    // Reuses doctor's rustc-target-libdir resolution (src/rust/tools.rs) so
    // collection can never resolve a different rustc/toolchain than the one
    // doctor already validated has llvm-profdata/llvm-cov installed.
    // Resolution failures fall back to the bare tool name (relying on PATH)
    // rather than erroring, since doctor already confirmed availability.
    if let Ok(target_libdir) = rustc_target_libdir(runner, cwd, None, &env_to_os(environment))
        && let Some(candidate) = llvm_bin_dir(&target_libdir)
            .map(|bin_dir| bin_dir.join(tool))
            .filter(|candidate| candidate.is_file())
    {
        return Ok(candidate.to_string_lossy().into_owned());
    }

    Ok(tool.to_owned())
}

fn normalize_and_intern(
    store: &mut Store,
    campaign: &CampaignId,
    exported_json: &[u8],
    filters: &CoverageFilters,
    families: &[SignalFamily],
) -> Result<BTreeMap<SignalFamily, Vec<u32>>, CollectError> {
    let normalized = parse_llvm_export(exported_json, filters, families)?;
    let descriptors = normalized.into_descriptors();
    let ids = store.intern_elements(campaign, &descriptors)?;
    Ok(signal_set_from_ids(&descriptors, &ids))
}

fn signal_set_from_ids(
    descriptors: &[SignalElementDescriptor],
    ids: &BTreeMap<String, u32>,
) -> BTreeMap<SignalFamily, Vec<u32>> {
    let mut signals: BTreeMap<SignalFamily, Vec<u32>> = BTreeMap::new();
    for descriptor in descriptors {
        if let Some(id) = ids.get(&descriptor.canonical_key) {
            signals.entry(descriptor.family).or_default().push(*id);
        }
    }
    for elements in signals.values_mut() {
        elements.sort_unstable();
        elements.dedup();
    }
    signals
}

fn summary_from_store(
    store: &Store,
    campaign_id: &CampaignId,
    selected: BTreeSet<&TestKey>,
    already_incomplete: bool,
) -> Result<CollectionSummary, StoreError> {
    let stored = store.load_campaign(campaign_id)?;
    let completed = stored
        .campaign
        .observations
        .iter()
        .filter(|observation| selected.contains(&observation.key))
        .count();
    // A passed observation with an empty signal set is not evidence of a
    // failed collection: a test whose entire body lives in test-only code
    // (e.g. asserting invariants over a `const` table, touching no
    // instrumented production function) legitimately exercises zero
    // production regions. A real collection failure (a failed subprocess,
    // an unparsable export) already surfaces as a hard error before an
    // observation is ever saved, so `Outcome::Passed` alone is sufficient
    // evidence this test's collection completed.
    let all_observations_complete = stored
        .campaign
        .observations
        .iter()
        .filter(|observation| selected.contains(&observation.key))
        .all(|observation| observation.outcome == Outcome::Passed);
    let total = selected.len();
    Ok(CollectionSummary {
        total,
        completed,
        status: if !already_incomplete && completed == total && all_observations_complete {
            CollectionStatus::Complete
        } else {
            CollectionStatus::Incomplete
        },
    })
}

fn test_key_hash(key: &TestKey) -> Result<String, serde_json::Error> {
    let mut hasher = Sha256::new();
    hasher.update(serde_json::to_vec(key)?);
    Ok(hex::encode(hasher.finalize()))
}

fn cargo_command<I>(args: I, cwd: &Path, env: BTreeMap<OsString, OsString>) -> CommandSpec
where
    I: IntoIterator<Item = String>,
{
    CommandSpec {
        program: OsString::from("cargo"),
        args: args.into_iter().map(OsString::from).collect(),
        cwd: cwd.to_path_buf(),
        env,
        stdout_capture: StdoutCapture::Bounded,
    }
}

fn toml_string(path: &Path) -> String {
    let mut escaped = String::with_capacity(path.as_os_str().len() + 2);
    escaped.push('"');
    for ch in path.to_string_lossy().chars() {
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

fn command_failed(spec: CommandSpec, output: CommandOutput) -> CollectError {
    CollectError::CommandFailed {
        command: spec.display(),
        status: output.status,
        stdout: output.diagnostic_stdout(),
        stderr: output.diagnostic_stderr(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};

    use tempfile::tempdir;

    use crate::model::{
        BuildPlatform, CampaignId, Outcome, SignalElementDescriptor, SignalFamily, TestKey,
        TestObservation,
    };
    use crate::process::{
        CommandOutput, CommandRunner, CommandSpec, MAX_CAPTURE_BYTES, ProcessError, StdoutCapture,
    };
    use crate::rust::discovery::{DiscoveredTest, TestCatalog};
    use crate::rust::llvm_json::{CoverageFilters, parse_llvm_export};
    use crate::store::Store;

    use super::{
        CollectError, CollectRequest, CollectionStatus, CollectorOptions, CollectorRequest,
        RustCollector, ValidationRequest, test_key_hash,
    };

    #[test]
    fn show_env_does_not_receive_cargo_selection_arguments() {
        let temp = tempdir().unwrap();
        let request = CollectorRequest {
            cargo_args: vec!["--workspace".to_owned(), "--all-features".to_owned()],
            cwd: temp.path().to_path_buf(),
            tool_config_path: temp.path().join("target/testsweeper/list.toml"),
            build_dir: temp.path().join("target/testsweeper/instrumented"),
            catalog: TestCatalog { tests: Vec::new() },
            branch: true,
        };

        assert_eq!(
            request.show_env_command().display(),
            "cargo llvm-cov show-env --sh --branch"
        );
        assert_eq!(
            request.discovery_request().cargo_args,
            vec!["--workspace", "--all-features"]
        );
    }

    #[test]
    fn validation_collects_one_fresh_selected_suite_profile_and_normalizes_it() {
        let temp = tempdir().unwrap();
        let (mut store, campaign) = prepared_store(temp.path());
        let catalog = fake_catalog(temp.path());
        let runner = FakeRunner::new(temp.path());
        let collector = RustCollector::new(&runner, CollectorOptions::default());
        let instrumented = collector
            .build(&CollectorRequest {
                cargo_args: vec!["--workspace".to_owned()],
                cwd: temp.path().to_path_buf(),
                tool_config_path: temp.path().join("target/testsweeper/list.toml"),
                build_dir: temp
                    .path()
                    .join("target/testsweeper/instrumented/validation"),
                catalog,
                branch: false,
            })
            .unwrap();
        let tool_config_path = temp.path().join("target/testsweeper/validation.toml");
        std::fs::create_dir_all(tool_config_path.parent().unwrap()).unwrap();
        std::fs::write(
            &tool_config_path,
            "[profile.testsweeper-validation]\nretries = 0\ndefault-filter = \"all()\"\n",
        )
        .unwrap();

        let selected = instrumented
            .tests
            .iter()
            .map(|test| test.key.clone())
            .collect::<Vec<_>>();
        let signals = collector
            .collect_validation(&mut ValidationRequest {
                campaign_id: campaign,
                store: &mut store,
                catalog: instrumented,
                raw_dir: temp.path().join("target/testsweeper/validation/raw"),
                artifact_dir: temp.path().join("target/testsweeper/validation/artifacts"),
                profile: "testsweeper-validation".to_owned(),
                tool_config_path,
                filters: CoverageFilters::new(
                    vec![temp.path().to_path_buf()],
                    Vec::new(),
                    Vec::new(),
                )
                .unwrap(),
                families: vec![SignalFamily::Regions],
                selected,
            })
            .unwrap();

        assert_eq!(signals[&SignalFamily::Regions], vec![1]);
        assert_eq!(runner.portfolio_runs(), 1);
        assert_eq!(runner.merge_inputs().len(), 1);
        // All three fake tests were selected, spanning two distinct
        // discovered binaries, so export runs once per binary (never both
        // binaries in one call) and each call lists exactly one object.
        assert_eq!(runner.export_objects().len(), 2);
        for objects in runner.export_objects() {
            assert_eq!(objects.len(), 1);
        }
    }

    #[test]
    fn validation_scopes_llvm_cov_export_objects_to_the_selected_portfolio_only() {
        // Regression test: run_llvm_cov_export used to receive -object for
        // every discovered workspace binary regardless of which tests were
        // actually being validated. Scope it to just the selected
        // portfolio's tests instead (see the comment in collect_validation).
        let temp = tempdir().unwrap();
        let (mut store, campaign) = prepared_store(temp.path());
        let catalog = fake_catalog(temp.path());
        let runner = FakeRunner::new(temp.path());
        let collector = RustCollector::new(&runner, CollectorOptions::default());
        let instrumented = collector
            .build(&CollectorRequest {
                cargo_args: vec!["--workspace".to_owned()],
                cwd: temp.path().to_path_buf(),
                tool_config_path: temp.path().join("target/testsweeper/list.toml"),
                build_dir: temp
                    .path()
                    .join("target/testsweeper/instrumented/validation-scope"),
                catalog,
                branch: false,
            })
            .unwrap();
        let tool_config_path = temp.path().join("target/testsweeper/validation-scope.toml");
        std::fs::create_dir_all(tool_config_path.parent().unwrap()).unwrap();
        std::fs::write(
            &tool_config_path,
            "[profile.testsweeper-validation]\nretries = 0\ndefault-filter = \"all()\"\n",
        )
        .unwrap();

        // Only select "gamma" (the single test in the second binary), not
        // the two "alpha"/"beta" tests sharing the first binary.
        let gamma_key = instrumented
            .tests
            .iter()
            .find(|test| test.key.name == "gamma")
            .unwrap()
            .key
            .clone();

        collector
            .collect_validation(&mut ValidationRequest {
                campaign_id: campaign,
                store: &mut store,
                catalog: instrumented,
                raw_dir: temp.path().join("target/testsweeper/validation-scope/raw"),
                artifact_dir: temp
                    .path()
                    .join("target/testsweeper/validation-scope/artifacts"),
                profile: "testsweeper-validation".to_owned(),
                tool_config_path,
                filters: CoverageFilters::new(
                    vec![temp.path().to_path_buf()],
                    Vec::new(),
                    Vec::new(),
                )
                .unwrap(),
                families: vec![SignalFamily::Regions],
                selected: vec![gamma_key],
            })
            .unwrap();

        assert_eq!(runner.export_objects().len(), 1);
        assert_eq!(runner.export_objects()[0].len(), 1);
    }

    #[test]
    fn collect_remaining_skips_previously_saved_tests_and_preserves_resume_bitmaps() {
        let temp = tempdir().unwrap();
        let (mut store, campaign) = prepared_store(temp.path());
        let catalog = fake_catalog(temp.path());
        let pre_saved_key = catalog.tests[1].key.clone();
        store
            .save_observation(
                &campaign,
                &TestObservation {
                    key: pre_saved_key.clone(),
                    outcome: Outcome::Passed,
                    duration_ms: 7,
                    instrumented_duration_ms: Some(11),
                    signals: BTreeMap::from([(SignalFamily::Regions, vec![77])]),
                },
            )
            .unwrap();

        let runner = FakeRunner::new(temp.path());
        let instrumented = RustCollector::new(&runner, CollectorOptions::default())
            .build(&CollectorRequest {
                cargo_args: vec!["--workspace".to_owned()],
                cwd: temp.path().to_path_buf(),
                tool_config_path: temp.path().join("target/testsweeper/list.toml"),
                build_dir: temp
                    .path()
                    .join("target/testsweeper/instrumented/campaign-a"),
                catalog: catalog.clone(),
                branch: false,
            })
            .unwrap();

        let summary = RustCollector::new(&runner, CollectorOptions::default())
            .collect_remaining(&mut CollectRequest {
                campaign_id: campaign.clone(),
                store: &mut store,
                catalog: instrumented,
                raw_dir: temp.path().join("target/testsweeper/campaign-a/raw"),
                artifact_dir: temp.path().join("target/testsweeper/campaign-a/artifacts"),
                tool_config_dir: temp.path().join("target/testsweeper/campaign-a/config"),
                filters: CoverageFilters::new(vec![temp.path().to_path_buf()], vec![], vec![])
                    .unwrap(),
                families: vec![SignalFamily::Regions],
                baseline_durations: baseline_durations(&catalog),
                cancelled: Arc::new(AtomicBool::new(false)),
            })
            .unwrap();

        let run_filters = runner.run_filters();
        assert_eq!(
            run_filters,
            vec![
                vec![
                    "--package".to_owned(),
                    catalog.tests[0].key.package_id.clone(),
                    "--lib".to_owned(),
                    "--".to_owned(),
                    catalog.tests[0].key.name.clone(),
                    "--exact".to_owned(),
                ],
                vec![
                    "--package".to_owned(),
                    catalog.tests[2].key.package_id.clone(),
                    "--test".to_owned(),
                    catalog.tests[2].key.target_name.clone(),
                    "--".to_owned(),
                    catalog.tests[2].key.name.clone(),
                    "--exact".to_owned(),
                ],
            ]
        );
        assert_eq!(summary.status, CollectionStatus::Complete);
        assert_eq!(summary.completed, 3);

        let stored = store.load_campaign(&campaign).unwrap();
        assert_eq!(stored.campaign.observations.len(), 3);
        let resumed = stored
            .campaign
            .observations
            .iter()
            .find(|observation| observation.key == pre_saved_key)
            .unwrap();
        assert_eq!(resumed.signals[&SignalFamily::Regions], vec![77]);
        assert_eq!(stored.signal_elements.len(), 1);
        let collected_signal_sets = stored
            .campaign
            .observations
            .iter()
            .filter(|observation| observation.key != pre_saved_key)
            .map(|observation| observation.signals[&SignalFamily::Regions].clone())
            .collect::<Vec<_>>();
        assert_eq!(collected_signal_sets, vec![vec![1], vec![1]]);
    }

    #[test]
    fn collect_remaining_scopes_llvm_cov_export_objects_to_each_tests_own_binary() {
        // Regression test: llvm-cov export used to receive -object for every
        // discovered test binary in the whole workspace on every single
        // per-test call. Against a real multi-crate workspace, that makes
        // llvm-cov see multiple, differently compiled copies of any source
        // file shared across binaries and it silently reports zero coverage
        // instead of correlating a test's profile against its own binary.
        let temp = tempdir().unwrap();
        let (mut store, campaign) = prepared_store(temp.path());
        let catalog = fake_catalog(temp.path());
        let runner = FakeRunner::new(temp.path());
        let instrumented = RustCollector::new(&runner, CollectorOptions::default())
            .build(&CollectorRequest {
                cargo_args: vec!["--workspace".to_owned()],
                cwd: temp.path().to_path_buf(),
                tool_config_path: temp.path().join("target/testsweeper/list.toml"),
                build_dir: temp
                    .path()
                    .join("target/testsweeper/instrumented/campaign-scope"),
                catalog: catalog.clone(),
                branch: false,
            })
            .unwrap();

        RustCollector::new(&runner, CollectorOptions::default())
            .collect_remaining(&mut CollectRequest {
                campaign_id: campaign.clone(),
                store: &mut store,
                catalog: instrumented,
                raw_dir: temp.path().join("target/testsweeper/campaign-scope/raw"),
                artifact_dir: temp
                    .path()
                    .join("target/testsweeper/campaign-scope/artifacts"),
                tool_config_dir: temp.path().join("target/testsweeper/campaign-scope/config"),
                filters: CoverageFilters::new(vec![temp.path().to_path_buf()], vec![], vec![])
                    .unwrap(),
                families: vec![SignalFamily::Regions],
                baseline_durations: baseline_durations(&catalog),
                cancelled: Arc::new(AtomicBool::new(false)),
            })
            .unwrap();

        // catalog.tests[0] and [1] (alpha, beta) share one discovered
        // binary; [2] (gamma) has a different one. Each of the three
        // per-test export calls must list only that one test's own binary.
        for objects in runner.export_objects() {
            assert_eq!(
                objects.len(),
                1,
                "expected exactly one -object per per-test export call, got {objects:?}"
            );
        }
    }

    #[test]
    fn collect_remaining_records_baseline_duration_separately_from_instrumented_duration() {
        let temp = tempdir().unwrap();
        let (mut store, campaign) = prepared_store(temp.path());
        let catalog = fake_catalog(temp.path());
        let runner = FakeRunner::new(temp.path());
        let instrumented = RustCollector::new(&runner, CollectorOptions::default())
            .build(&CollectorRequest {
                cargo_args: vec!["--workspace".to_owned()],
                cwd: temp.path().to_path_buf(),
                tool_config_path: temp.path().join("target/testsweeper/list.toml"),
                build_dir: temp
                    .path()
                    .join("target/testsweeper/instrumented/campaign-baseline"),
                catalog: catalog.clone(),
                branch: false,
            })
            .unwrap();

        RustCollector::new(&runner, CollectorOptions::default())
            .collect_remaining(&mut CollectRequest {
                campaign_id: campaign.clone(),
                store: &mut store,
                catalog: instrumented,
                raw_dir: temp.path().join("target/testsweeper/campaign-baseline/raw"),
                artifact_dir: temp
                    .path()
                    .join("target/testsweeper/campaign-baseline/artifacts"),
                tool_config_dir: temp
                    .path()
                    .join("target/testsweeper/campaign-baseline/config"),
                filters: CoverageFilters::new(vec![temp.path().to_path_buf()], vec![], vec![])
                    .unwrap(),
                families: vec![SignalFamily::Regions],
                baseline_durations: baseline_durations(&catalog),
                cancelled: Arc::new(AtomicBool::new(false)),
            })
            .unwrap();

        let stored = store.load_campaign(&campaign).unwrap();
        for (index, test) in catalog.tests.iter().enumerate() {
            let observation = stored
                .campaign
                .observations
                .iter()
                .find(|observation| observation.key == test.key)
                .unwrap();
            assert_eq!(observation.duration_ms, 100 + index as u64);
            assert!(observation.instrumented_duration_ms.is_some());
        }
    }

    #[test]
    fn collect_remaining_ignores_stale_raw_profiles_from_prior_attempts() {
        let temp = tempdir().unwrap();
        let (mut store, campaign) = prepared_store(temp.path());
        let catalog = fake_catalog(temp.path());
        for test in &catalog.tests[1..] {
            store
                .save_observation(
                    &campaign,
                    &TestObservation {
                        key: test.key.clone(),
                        outcome: Outcome::Passed,
                        duration_ms: 5,
                        instrumented_duration_ms: Some(8),
                        signals: BTreeMap::from([(SignalFamily::Regions, vec![77])]),
                    },
                )
                .unwrap();
        }
        let raw_dir = temp.path().join("target/testsweeper/campaign-stale/raw");
        std::fs::create_dir_all(&raw_dir).unwrap();
        let stale_profile = raw_dir.join(format!(
            "{}-stale-before-resume.profraw",
            test_key_hash(&catalog.tests[0].key).unwrap()
        ));
        std::fs::write(&stale_profile, b"stale").unwrap();
        let runner = FakeRunner::new(temp.path());
        let instrumented = RustCollector::new(&runner, CollectorOptions::default())
            .build(&CollectorRequest {
                cargo_args: vec!["--workspace".to_owned()],
                cwd: temp.path().to_path_buf(),
                tool_config_path: temp.path().join("target/testsweeper/list.toml"),
                build_dir: temp
                    .path()
                    .join("target/testsweeper/instrumented/campaign-stale"),
                catalog: catalog.clone(),
                branch: false,
            })
            .unwrap();

        RustCollector::new(&runner, CollectorOptions::default())
            .collect_remaining(&mut CollectRequest {
                campaign_id: campaign,
                store: &mut store,
                catalog: instrumented,
                raw_dir,
                artifact_dir: temp
                    .path()
                    .join("target/testsweeper/campaign-stale/artifacts"),
                tool_config_dir: temp.path().join("target/testsweeper/campaign-stale/config"),
                filters: CoverageFilters::new(vec![temp.path().to_path_buf()], vec![], vec![])
                    .unwrap(),
                families: vec![SignalFamily::Regions],
                baseline_durations: baseline_durations(&catalog),
                cancelled: Arc::new(AtomicBool::new(false)),
            })
            .unwrap();

        let merge_inputs = runner.merge_inputs();
        assert_eq!(merge_inputs.len(), 1);
        assert!(
            !merge_inputs[0].contains(&stale_profile),
            "stale profile was merged: {merge_inputs:?}"
        );
    }

    #[test]
    fn llvm_cov_export_deduplicates_instrumented_object_inputs() {
        let temp = tempdir().unwrap();
        let (mut store, campaign) = prepared_store(temp.path());
        let catalog = fake_catalog(temp.path());
        let runner = FakeRunner::new(temp.path());
        let instrumented = RustCollector::new(&runner, CollectorOptions::default())
            .build(&CollectorRequest {
                cargo_args: vec!["--workspace".to_owned()],
                cwd: temp.path().to_path_buf(),
                tool_config_path: temp.path().join("target/testsweeper/list.toml"),
                build_dir: temp
                    .path()
                    .join("target/testsweeper/instrumented/campaign-objects"),
                catalog: catalog.clone(),
                branch: false,
            })
            .unwrap();

        RustCollector::new(&runner, CollectorOptions::default())
            .collect_remaining(&mut CollectRequest {
                campaign_id: campaign,
                store: &mut store,
                catalog: instrumented,
                raw_dir: temp.path().join("target/testsweeper/campaign-objects/raw"),
                artifact_dir: temp
                    .path()
                    .join("target/testsweeper/campaign-objects/artifacts"),
                tool_config_dir: temp
                    .path()
                    .join("target/testsweeper/campaign-objects/config"),
                filters: CoverageFilters::new(vec![temp.path().to_path_buf()], vec![], vec![])
                    .unwrap(),
                families: vec![SignalFamily::Regions],
                baseline_durations: baseline_durations(&catalog),
                cancelled: Arc::new(AtomicBool::new(false)),
            })
            .unwrap();

        let export_objects = runner.export_objects();
        assert!(!export_objects.is_empty());
        for objects in export_objects {
            let unique = objects.iter().collect::<std::collections::BTreeSet<_>>();
            assert_eq!(
                objects.len(),
                unique.len(),
                "duplicate objects: {objects:?}"
            );
        }
    }

    #[test]
    fn resolve_llvm_tool_falls_back_to_rustc_target_libdir_when_not_overridden() {
        struct RustcOnlyRunner {
            target_libdir: PathBuf,
        }

        impl CommandRunner for RustcOnlyRunner {
            fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, ProcessError> {
                assert_eq!(spec.program, std::ffi::OsStr::new("rustc"));
                assert_eq!(
                    spec.args,
                    vec![
                        std::ffi::OsString::from("--print"),
                        std::ffi::OsString::from("target-libdir"),
                    ]
                );
                Ok(output(0, self.target_libdir.display().to_string(), ""))
            }
        }

        let temp = tempdir().unwrap();
        let target_libdir = temp.path().join("lib/rustlib/host/lib");
        let bin_dir = temp.path().join("lib/rustlib/host/bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::write(bin_dir.join("llvm-cov"), b"").unwrap();

        let runner = RustcOnlyRunner {
            target_libdir: target_libdir.clone(),
        };
        let environment = super::CoverageEnvironment::new();

        let resolved =
            super::resolve_llvm_tool(&runner, &environment, temp.path(), "LLVM_COV", "llvm-cov")
                .unwrap();

        assert_eq!(PathBuf::from(resolved), bin_dir.join("llvm-cov"));
    }

    #[test]
    fn llvm_cov_export_uses_full_stdout_for_json_larger_than_diagnostics() {
        let temp = tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src")).unwrap();
        std::fs::write(temp.path().join("src/lib.rs"), "pub fn covered() {}\n").unwrap();
        let runner = FakeRunner::new(temp.path()).with_llvm_padding(MAX_CAPTURE_BYTES + 4096);
        let catalog = fake_catalog(temp.path());
        let environment = BTreeMap::from([(
            "LLVM_COV".to_owned(),
            temp.path().join("bin/llvm-cov").display().to_string(),
        )]);

        let output = super::run_llvm_cov_export(
            &runner,
            &environment,
            &catalog.tests,
            &temp.path().join("coverage.profdata"),
            temp.path(),
        )
        .unwrap();
        assert!(output.stdout.len() > MAX_CAPTURE_BYTES);
        let coverage = parse_llvm_export(
            &output.stdout,
            &CoverageFilters::new(vec![temp.path().to_path_buf()], Vec::new(), Vec::new()).unwrap(),
            &[SignalFamily::Regions],
        )
        .unwrap();

        assert_eq!(coverage.elements.len(), 1);
        assert_eq!(runner.export_capture_modes(), vec![StdoutCapture::Full]);
    }

    #[test]
    fn collect_remaining_stops_between_tests_when_cancelled_without_partial_save() {
        let temp = tempdir().unwrap();
        let (mut store, campaign) = prepared_store(temp.path());
        let catalog = fake_catalog(temp.path());
        let runner = FakeRunner::new(temp.path()).with_cancel_after_first();
        let instrumented = RustCollector::new(&runner, CollectorOptions::default())
            .build(&CollectorRequest {
                cargo_args: vec!["--workspace".to_owned()],
                cwd: temp.path().to_path_buf(),
                tool_config_path: temp.path().join("target/testsweeper/list.toml"),
                build_dir: temp
                    .path()
                    .join("target/testsweeper/instrumented/campaign-cancel"),
                catalog: catalog.clone(),
                branch: false,
            })
            .unwrap();
        let cancelled = runner.cancelled_flag.clone();

        let summary = RustCollector::new(&runner, CollectorOptions::default())
            .collect_remaining(&mut CollectRequest {
                campaign_id: campaign.clone(),
                store: &mut store,
                catalog: instrumented,
                raw_dir: temp.path().join("target/testsweeper/campaign-cancel/raw"),
                artifact_dir: temp
                    .path()
                    .join("target/testsweeper/campaign-cancel/artifacts"),
                tool_config_dir: temp
                    .path()
                    .join("target/testsweeper/campaign-cancel/config"),
                filters: CoverageFilters::new(vec![temp.path().to_path_buf()], vec![], vec![])
                    .unwrap(),
                families: vec![SignalFamily::Regions],
                baseline_durations: baseline_durations(&catalog),
                cancelled,
            })
            .unwrap();

        assert_eq!(summary.status, CollectionStatus::Incomplete);
        assert_eq!(summary.completed, 1);
        assert_eq!(runner.run_filters().len(), 1);
        let stored = store.load_campaign(&campaign).unwrap();
        assert_eq!(stored.campaign.observations.len(), 1);
        assert_eq!(stored.campaign.observations[0].key, catalog.tests[0].key);
    }

    #[test]
    fn resumed_pass_with_legitimately_empty_signals_counts_as_complete() {
        // A passed observation with an empty signal set is not evidence of
        // a failed collection on its own: a test whose entire body lives in
        // test-only code (e.g. validating a `const` table, touching no
        // instrumented production function) legitimately produces zero
        // production regions. Resuming such an observation should not force
        // re-collection, and it shouldn't block the campaign from
        // completing. A genuine "coverage was never captured" case is
        // caught separately: run_one errors with MissingTestProfiles
        // instead of ever saving a Passed+empty observation for it.
        let temp = tempdir().unwrap();
        let (mut store, campaign) = prepared_store(temp.path());
        let catalog = fake_catalog(temp.path());
        for test in &catalog.tests {
            store
                .save_observation(
                    &campaign,
                    &TestObservation {
                        key: test.key.clone(),
                        outcome: Outcome::Passed,
                        duration_ms: 5,
                        instrumented_duration_ms: Some(8),
                        signals: BTreeMap::new(),
                    },
                )
                .unwrap();
        }
        let runner = FakeRunner::new(temp.path());
        let instrumented = RustCollector::new(&runner, CollectorOptions::default())
            .build(&CollectorRequest {
                cargo_args: vec!["--workspace".to_owned()],
                cwd: temp.path().to_path_buf(),
                tool_config_path: temp.path().join("target/testsweeper/list.toml"),
                build_dir: temp
                    .path()
                    .join("target/testsweeper/instrumented/campaign-empty"),
                catalog: catalog.clone(),
                branch: false,
            })
            .unwrap();

        let summary = RustCollector::new(&runner, CollectorOptions::default())
            .collect_remaining(&mut CollectRequest {
                campaign_id: campaign,
                store: &mut store,
                catalog: instrumented,
                raw_dir: temp.path().join("target/testsweeper/campaign-empty/raw"),
                artifact_dir: temp
                    .path()
                    .join("target/testsweeper/campaign-empty/artifacts"),
                tool_config_dir: temp.path().join("target/testsweeper/campaign-empty/config"),
                filters: CoverageFilters::new(vec![temp.path().to_path_buf()], vec![], vec![])
                    .unwrap(),
                families: vec![SignalFamily::Regions],
                baseline_durations: baseline_durations(&catalog),
                cancelled: Arc::new(AtomicBool::new(false)),
            })
            .unwrap();

        assert_eq!(summary.status, CollectionStatus::Complete);
        assert!(runner.run_filters().is_empty());
    }

    #[test]
    fn passed_test_with_no_captured_profile_errors_instead_of_recording_empty_signals() {
        let temp = tempdir().unwrap();
        let (mut store, campaign) = prepared_store(temp.path());
        let catalog = fake_catalog(temp.path());
        let runner =
            FakeRunner::new(temp.path()).with_no_profiles_for(catalog.tests[0].key.clone());
        let instrumented = RustCollector::new(&runner, CollectorOptions::default())
            .build(&CollectorRequest {
                cargo_args: vec!["--workspace".to_owned()],
                cwd: temp.path().to_path_buf(),
                tool_config_path: temp.path().join("target/testsweeper/list.toml"),
                build_dir: temp
                    .path()
                    .join("target/testsweeper/instrumented/campaign-missing-profile"),
                catalog: catalog.clone(),
                branch: false,
            })
            .unwrap();

        let error = RustCollector::new(&runner, CollectorOptions::default())
            .collect_remaining(&mut CollectRequest {
                campaign_id: campaign,
                store: &mut store,
                catalog: instrumented,
                raw_dir: temp
                    .path()
                    .join("target/testsweeper/campaign-missing-profile/raw"),
                artifact_dir: temp
                    .path()
                    .join("target/testsweeper/campaign-missing-profile/artifacts"),
                tool_config_dir: temp
                    .path()
                    .join("target/testsweeper/campaign-missing-profile/config"),
                filters: CoverageFilters::new(vec![temp.path().to_path_buf()], vec![], vec![])
                    .unwrap(),
                families: vec![SignalFamily::Regions],
                baseline_durations: baseline_durations(&catalog),
                cancelled: Arc::new(AtomicBool::new(false)),
            })
            .unwrap_err();

        assert!(
            matches!(error, CollectError::MissingTestProfiles(key) if *key == catalog.tests[0].key)
        );
    }

    fn prepared_store(root: &Path) -> (Store, CampaignId) {
        let mut store = Store::open(root.join("testsweeper.sqlite")).unwrap();
        let campaign = store
            .begin_or_resume(
                &crate::store::CampaignSeed {
                    fingerprint: crate::model::CampaignFingerprint("fingerprint".to_owned()),
                    semantic_fingerprint: "semantic".to_owned(),
                    environment: crate::store::EnvironmentKey {
                        os: "test-os".to_owned(),
                        architecture: "test-arch".to_owned(),
                        target_triple: "test-target".to_owned(),
                        cargo_profile: "test".to_owned(),
                        cpu_count: 1,
                    },
                    metadata: serde_json::json!({}),
                },
                crate::store::RefreshMode::Refresh,
            )
            .unwrap();
        (store, campaign.id)
    }

    fn fake_catalog(root: &Path) -> TestCatalog {
        TestCatalog {
            tests: vec![
                fake_test(root, "crate", "lib", "crate", "crate", "alpha"),
                fake_test(root, "crate", "lib", "crate", "crate", "beta"),
                fake_test(
                    root,
                    "crate",
                    "test",
                    "integration",
                    "crate::integration",
                    "gamma",
                ),
            ],
        }
    }

    fn baseline_durations(catalog: &TestCatalog) -> BTreeMap<TestKey, u64> {
        catalog
            .tests
            .iter()
            .enumerate()
            .map(|(index, test)| (test.key.clone(), 100 + index as u64))
            .collect()
    }

    fn fake_test(
        root: &Path,
        package_id: &str,
        target_kind: &str,
        target_name: &str,
        binary_id: &str,
        name: &str,
    ) -> DiscoveredTest {
        DiscoveredTest {
            key: TestKey {
                package_id: package_id.to_owned(),
                target_kind: target_kind.to_owned(),
                target_name: target_name.to_owned(),
                binary_id: binary_id.to_owned(),
                name: name.to_owned(),
                build_platform: BuildPlatform::Target,
            },
            binary_path: root.join(format!("{binary_id}-{name}")),
            cwd: root.to_path_buf(),
            ignored: false,
        }
    }

    struct FakeRunner {
        root: PathBuf,
        run_filters: Mutex<Vec<Vec<String>>>,
        merge_inputs: Mutex<Vec<Vec<PathBuf>>>,
        export_objects: Mutex<Vec<Vec<PathBuf>>>,
        portfolio_runs: Mutex<usize>,
        export_capture_modes: Mutex<Vec<StdoutCapture>>,
        llvm_padding: usize,
        nextest_list: String,
        cancelled_flag: Arc<AtomicBool>,
        cancel_after_nextest_runs: Mutex<VecDeque<usize>>,
        no_profiles_for: Option<TestKey>,
    }

    impl FakeRunner {
        fn new(root: &Path) -> Self {
            Self {
                root: root.to_path_buf(),
                run_filters: Mutex::new(Vec::new()),
                merge_inputs: Mutex::new(Vec::new()),
                export_objects: Mutex::new(Vec::new()),
                portfolio_runs: Mutex::new(0),
                export_capture_modes: Mutex::new(Vec::new()),
                llvm_padding: 0,
                nextest_list: nextest_json(root),
                cancelled_flag: Arc::new(AtomicBool::new(false)),
                cancel_after_nextest_runs: Mutex::new(VecDeque::new()),
                no_profiles_for: None,
            }
        }

        fn with_cancel_after_first(self) -> Self {
            self.cancel_after_nextest_runs.lock().unwrap().push_back(1);
            self
        }

        fn with_no_profiles_for(mut self, key: TestKey) -> Self {
            self.no_profiles_for = Some(key);
            self
        }

        fn with_llvm_padding(mut self, bytes: usize) -> Self {
            self.llvm_padding = bytes;
            self
        }

        fn run_filters(&self) -> Vec<Vec<String>> {
            self.run_filters.lock().unwrap().clone()
        }

        fn merge_inputs(&self) -> Vec<Vec<PathBuf>> {
            self.merge_inputs.lock().unwrap().clone()
        }

        fn export_objects(&self) -> Vec<Vec<PathBuf>> {
            self.export_objects.lock().unwrap().clone()
        }

        fn portfolio_runs(&self) -> usize {
            *self.portfolio_runs.lock().unwrap()
        }

        fn export_capture_modes(&self) -> Vec<StdoutCapture> {
            self.export_capture_modes.lock().unwrap().clone()
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, ProcessError> {
            let args = spec
                .args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            if args.starts_with(&[
                "llvm-cov".to_owned(),
                "show-env".to_owned(),
                "--sh".to_owned(),
            ]) {
                Ok(output(0, show_env(&self.root), ""))
            } else if args.starts_with(&[
                "nextest".to_owned(),
                "list".to_owned(),
                "--message-format".to_owned(),
                "json".to_owned(),
            ]) {
                Ok(output(0, self.nextest_list.clone(), ""))
            } else if args.starts_with(&["nextest".to_owned(), "run".to_owned()]) {
                if !args.iter().any(|arg| arg == "--") {
                    *self.portfolio_runs.lock().unwrap() += 1;
                    let profile = spec.env[std::ffi::OsStr::new("LLVM_PROFILE_FILE")]
                        .to_string_lossy()
                        .replace("%m", "module")
                        .replace("%p", "123");
                    std::fs::create_dir_all(Path::new(&profile).parent().unwrap()).unwrap();
                    std::fs::write(profile, b"profile").unwrap();
                    return Ok(output(0, "", ""));
                }
                let filter_start = args.iter().rposition(|arg| arg == "--").unwrap();
                let selector_start = args[..filter_start]
                    .iter()
                    .rposition(|arg| arg == "--package")
                    .unwrap();
                self.run_filters
                    .lock()
                    .unwrap()
                    .push(args[selector_start..].to_vec());
                let test_name = args[filter_start + 1].clone();
                let junit_path = junit_path_from_tool_config(&args);
                std::fs::create_dir_all(junit_path.parent().unwrap()).unwrap();
                std::fs::write(
                        &junit_path,
                        format!(
                            r#"<testsuites><testsuite name="{}"><testcase name="{test_name}" time="0.012"/></testsuite></testsuites>"#,
                            binary_id_for(&test_name)
                        ),
                    )
                    .unwrap();
                let profile = spec.env[std::ffi::OsStr::new("LLVM_PROFILE_FILE")]
                    .to_string_lossy()
                    .replace("%m", "module")
                    .replace("%p", "123");
                std::fs::create_dir_all(Path::new(&profile).parent().unwrap()).unwrap();
                let skip_profile = self
                    .no_profiles_for
                    .as_ref()
                    .is_some_and(|key| key.name == test_name);
                if !skip_profile {
                    std::fs::write(profile, b"profile").unwrap();
                }
                let mut cancel_queue = self.cancel_after_nextest_runs.lock().unwrap();
                if let Some(remaining) = cancel_queue.front_mut() {
                    *remaining -= 1;
                    if *remaining == 0 {
                        self.cancelled_flag
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        cancel_queue.pop_front();
                    }
                }
                Ok(output(0, "", ""))
            } else if args.starts_with(&["merge".to_owned(), "-sparse".to_owned()]) {
                let output_index = args.iter().position(|arg| arg == "-o").unwrap();
                self.merge_inputs.lock().unwrap().push(
                    args[2..output_index]
                        .iter()
                        .map(PathBuf::from)
                        .collect::<Vec<_>>(),
                );
                Ok(output(0, "", ""))
            } else if args.starts_with(&["export".to_owned()]) {
                self.export_capture_modes
                    .lock()
                    .unwrap()
                    .push(spec.stdout_capture);
                self.export_objects.lock().unwrap().push(
                    args.windows(2)
                        .filter(|window| window[0] == "-object")
                        .map(|window| PathBuf::from(&window[1]))
                        .collect::<Vec<_>>(),
                );
                Ok(output(
                    0,
                    llvm_export_with_padding(&self.root, self.llvm_padding),
                    "",
                ))
            } else {
                panic!("unexpected command: {}", spec.display())
            }
        }
    }

    fn output(
        status: i32,
        stdout: impl Into<Vec<u8>>,
        stderr: impl Into<Vec<u8>>,
    ) -> CommandOutput {
        CommandOutput {
            status,
            stdout: stdout.into(),
            stderr: stderr.into(),
            stdout_truncated: false,
            stderr_truncated: false,
        }
    }

    fn show_env(root: &Path) -> String {
        format!(
            "export RUSTFLAGS='-C instrument-coverage'\nexport LLVM_COV='{}'\nexport LLVM_PROFDATA='{}'\n",
            root.join("bin/llvm-cov").display(),
            root.join("bin/llvm-profdata").display()
        )
    }

    fn nextest_json(root: &Path) -> String {
        format!(
            r#"{{
  "rust-build-meta": {{
    "target-directory": "{target}",
    "base-output-directories": ["debug"],
    "non-test-binaries": {{}},
    "build-script-out-dirs": {{}},
    "linked-paths": [],
    "target-platforms": [],
    "target-platform": null
  }},
  "test-count": 3,
  "rust-suites": {{
    "crate": {{
      "package-name": "crate",
      "binary-id": "crate",
      "binary-name": "crate",
      "package-id": "crate",
      "kind": "lib",
      "binary-path": "{lib_bin}",
      "build-platform": "target",
      "cwd": "{root}",
      "status": "listed",
      "testcases": {{
        "alpha": {{ "kind": "test", "ignored": false, "filter-match": {{ "status": "matches" }} }},
        "beta": {{ "kind": "test", "ignored": false, "filter-match": {{ "status": "matches" }} }}
      }}
    }},
    "crate::integration": {{
      "package-name": "crate",
      "binary-id": "crate::integration",
      "binary-name": "integration",
      "package-id": "crate",
      "kind": "test",
      "binary-path": "{test_bin}",
      "build-platform": "target",
      "cwd": "{root}",
      "status": "listed",
      "testcases": {{
        "gamma": {{ "kind": "test", "ignored": false, "filter-match": {{ "status": "matches" }} }}
      }}
    }}
  }}
}}"#,
            target = root.join("target").display(),
            lib_bin = root.join("instrumented/crate").display(),
            test_bin = root.join("instrumented/integration").display(),
            root = root.display(),
        )
    }

    fn binary_id_for(test_name: &str) -> &'static str {
        match test_name {
            "gamma" => "crate::integration",
            _ => "crate",
        }
    }

    fn junit_path_from_tool_config(args: &[String]) -> PathBuf {
        let value = args
            .iter()
            .find_map(|arg| arg.strip_prefix("testsweeper:"))
            .expect("tool config arg");
        let text = std::fs::read_to_string(value).unwrap();
        let path_line = text
            .lines()
            .find_map(|line| line.strip_prefix("path = "))
            .expect("junit path");
        PathBuf::from(path_line.trim_matches('"'))
    }

    fn llvm_export_with_padding(root: &Path, padding: usize) -> String {
        format!(
            r#"{{
  "type": "llvm.coverage.json.export",
  "version": "2.0.1",
  "padding": "{padding}",
  "data": [
    {{
      "files": [
        {{
          "filename": "{source}",
          "segments": [],
          "summary": {{}}
        }}
      ],
      "functions": [
        {{
          "name": "covered",
          "filenames": ["{source}"],
          "regions": [[1, 1, 1, 8, 1, 0, 0, 0]],
          "branches": []
        }}
      ],
      "totals": {{}}
    }}
  ]
}}"#,
            source = root.join("src/lib.rs").display(),
            padding = "x".repeat(padding),
        )
    }

    #[allow(dead_code)]
    fn descriptors() -> Vec<SignalElementDescriptor> {
        vec![SignalElementDescriptor {
            family: SignalFamily::Regions,
            canonical_key: "src/lib.rs:1:1-1:8#0".to_owned(),
            display: BTreeMap::new(),
        }]
    }
}
