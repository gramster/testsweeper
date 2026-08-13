use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use cargo_metadata::TargetKind;
use nextest_metadata::{
    BuildPlatform as NextestBuildPlatform, RustTestBinaryKind, RustTestCaseSummary, RustTestKind,
    RustTestSuiteSummary, TestListSummary,
};
use thiserror::Error;

use crate::model::{BuildPlatform, TestKey};
use crate::process::{CommandRunner, CommandSpec, ProcessError, StdoutCapture};

const TOOL_NAME: &str = "testsweeper";
const TOOL_PROFILE: &str = "testsweeper";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveryRequest {
    pub cargo_args: Vec<String>,
    pub cwd: PathBuf,
    pub tool_config_path: PathBuf,
}

impl DiscoveryRequest {
    pub fn nextest_command(&self) -> CommandSpec {
        let mut args = vec![
            "nextest".to_owned(),
            "list".to_owned(),
            "--message-format".to_owned(),
            "json".to_owned(),
            "--profile".to_owned(),
            TOOL_PROFILE.to_owned(),
            "--tool-config-file".to_owned(),
            format!("{TOOL_NAME}:{}", self.tool_config_path.display()),
        ];
        args.extend(self.cargo_args.iter().cloned());
        let mut spec = cargo_command(args, &self.cwd);
        spec.stdout_capture = StdoutCapture::Full;
        spec
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TestCatalog {
    pub tests: Vec<DiscoveredTest>,
}

impl TestCatalog {
    pub fn find(&self, binary_id: &str, name: &str) -> Option<&DiscoveredTest> {
        self.tests
            .iter()
            .find(|test| test.key.binary_id == binary_id && test.key.name == name)
    }

    pub fn selected_keys(&self) -> impl Iterator<Item = &TestKey> {
        self.tests.iter().map(|test| &test.key)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiscoveredTest {
    pub key: TestKey,
    pub binary_path: PathBuf,
    pub cwd: PathBuf,
    pub ignored: bool,
}

impl DiscoveredTest {
    fn from_summary(
        suite: &RustTestSuiteSummary,
        name: &str,
        case: &RustTestCaseSummary,
    ) -> Result<Option<Self>, DiscoveryError> {
        ensure_supported_suite_kind(&suite.binary.kind, &suite.binary.binary_id.to_string())?;

        if !case.filter_match.is_match() {
            return Ok(None);
        }

        ensure_supported_test_kind(
            case.kind.as_ref(),
            &suite.binary.binary_id.to_string(),
            name,
        )?;

        Ok(Some(Self {
            key: TestKey {
                package_id: suite.binary.package_id.clone(),
                target_kind: suite.binary.kind.as_str().to_owned(),
                target_name: suite.binary.binary_name.clone(),
                binary_id: suite.binary.binary_id.to_string(),
                name: name.to_owned(),
                build_platform: map_build_platform(suite.binary.build_platform),
            },
            binary_path: suite.binary.binary_path.as_std_path().to_path_buf(),
            cwd: suite.cwd.as_std_path().to_path_buf(),
            ignored: case.ignored,
        }))
    }
}

#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error("failed to parse `cargo nextest list --message-format json`: {0}")]
    Json(#[from] serde_json::Error),
    #[error("nextest list output was not valid UTF-8: {0}")]
    Utf8(#[from] std::string::FromUtf8Error),
    #[error("failed to prepare testsweeper nextest config: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Process(#[from] ProcessError),
    #[error(
        "`{command}` exited with status {status} while discovering tests.\nstdout:\n{stdout}\nstderr:\n{stderr}"
    )]
    CommandFailed {
        command: String,
        status: i32,
        stdout: String,
        stderr: String,
    },
    #[error(
        "unsupported nextest binary kind `{kind}` for `{binary_id}`; testsweeper supports only lib, test, bin, and proc-macro suites"
    )]
    UnsupportedSuiteKind { kind: String, binary_id: String },
    #[error(
        "unsupported nextest testcase kind `{kind}` for `{binary_id}::{name}`; testsweeper supports only standard libtest `test` cases"
    )]
    UnsupportedTestKind {
        kind: String,
        binary_id: String,
        name: String,
    },
}

pub fn discover_tests(
    runner: &dyn CommandRunner,
    request: &DiscoveryRequest,
) -> Result<TestCatalog, DiscoveryError> {
    discover_tests_with_environment(runner, request, &BTreeMap::new())
}

pub(crate) fn discover_tests_with_environment(
    runner: &dyn CommandRunner,
    request: &DiscoveryRequest,
    environment: &BTreeMap<String, String>,
) -> Result<TestCatalog, DiscoveryError> {
    write_discovery_tool_config(&request.tool_config_path)?;

    let mut spec = request.nextest_command();
    spec.env = environment
        .iter()
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect();
    let output = runner.run(&spec)?;
    if !output.success() {
        return Err(DiscoveryError::CommandFailed {
            command: spec.display(),
            status: output.status,
            stdout: output.diagnostic_stdout(),
            stderr: output.diagnostic_stderr(),
        });
    }

    parse_nextest_list(&String::from_utf8(output.stdout)?)
}

pub fn parse_nextest_list(json: &str) -> Result<TestCatalog, DiscoveryError> {
    let summary: TestListSummary = TestListSummary::parse_json(json)?;
    let mut tests = Vec::new();

    for suite in summary.rust_suites.values() {
        ensure_supported_suite_kind(&suite.binary.kind, &suite.binary.binary_id.to_string())?;

        for (name, case) in &suite.test_cases {
            if let Some(test) = DiscoveredTest::from_summary(suite, name.as_str(), case)? {
                tests.push(test);
            }
        }
    }

    tests.sort_by(|left, right| left.key.cmp(&right.key));
    Ok(TestCatalog { tests })
}

fn write_discovery_tool_config(path: &Path) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    std::fs::write(
        path,
        format!("[profile.{TOOL_PROFILE}]\nfail-fast = false\nretries = 0\n"),
    )
}

fn ensure_supported_suite_kind(
    kind: &RustTestBinaryKind,
    binary_id: &str,
) -> Result<(), DiscoveryError> {
    match TargetKind::from(kind.as_str()) {
        TargetKind::Lib | TargetKind::Test | TargetKind::Bin | TargetKind::ProcMacro => Ok(()),
        _ => Err(DiscoveryError::UnsupportedSuiteKind {
            kind: kind.as_str().to_owned(),
            binary_id: binary_id.to_owned(),
        }),
    }
}

fn ensure_supported_test_kind(
    kind: Option<&RustTestKind>,
    binary_id: &str,
    name: &str,
) -> Result<(), DiscoveryError> {
    match kind.map(RustTestKind::as_str) {
        Some("test") => Ok(()),
        Some(other) => Err(DiscoveryError::UnsupportedTestKind {
            kind: other.to_owned(),
            binary_id: binary_id.to_owned(),
            name: name.to_owned(),
        }),
        None => Err(DiscoveryError::UnsupportedTestKind {
            kind: "custom-harness-or-missing-metadata".to_owned(),
            binary_id: binary_id.to_owned(),
            name: name.to_owned(),
        }),
    }
}

fn map_build_platform(platform: NextestBuildPlatform) -> BuildPlatform {
    match platform {
        NextestBuildPlatform::Host => BuildPlatform::Host,
        NextestBuildPlatform::Target => BuildPlatform::Target,
    }
}

fn cargo_command<I>(args: I, cwd: &Path) -> CommandSpec
where
    I: IntoIterator<Item = String>,
{
    CommandSpec {
        program: OsString::from("cargo"),
        args: args.into_iter().map(OsString::from).collect(),
        cwd: cwd.to_path_buf(),
        env: BTreeMap::new(),
        stdout_capture: StdoutCapture::Bounded,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use tempfile::tempdir;

    use crate::process::{
        CommandOutput, CommandRunner, CommandSpec, MAX_CAPTURE_BYTES, ProcessError, StdoutCapture,
    };

    #[test]
    fn discovery_keeps_binary_identity_for_duplicate_names() {
        let catalog =
            super::parse_nextest_list(include_str!("../../tests/fixtures/nextest-list.json"))
                .unwrap();
        let duplicates: Vec<_> = catalog
            .tests
            .iter()
            .filter(|test| test.key.name == "same_name")
            .collect();

        assert_eq!(duplicates.len(), 2);
        assert_ne!(duplicates[0].key.binary_id, duplicates[1].key.binary_id);
    }

    #[test]
    fn discovery_follows_filter_match_for_ignored_cases_and_non_matches() {
        let json = r#"{
  "rust-build-meta": {
    "target-directory": "/tmp/target",
    "base-output-directories": ["debug"],
    "non-test-binaries": {},
    "build-script-out-dirs": {},
    "linked-paths": [],
    "target-platforms": [],
    "target-platform": null
  },
  "test-count": 4,
  "rust-suites": {
    "crate": {
      "package-name": "crate",
      "binary-id": "crate",
      "binary-name": "crate",
      "package-id": "path+file:///tmp/crate#crate@0.1.0",
      "kind": "lib",
      "binary-path": "/tmp/target/debug/deps/crate-lib",
      "build-platform": "target",
      "cwd": "/tmp/crate",
      "status": "listed",
      "testcases": {
        "kept": {
          "kind": "test",
          "ignored": false,
          "filter-match": { "status": "matches" }
        },
        "default_ignored": {
          "kind": "test",
          "ignored": true,
          "filter-match": { "status": "mismatch", "reason": "ignored" }
        },
        "explicitly_selected_ignored": {
          "kind": "test",
          "ignored": true,
          "filter-match": { "status": "matches" }
        },
        "filtered_out": {
          "kind": "test",
          "ignored": false,
          "filter-match": { "status": "mismatch", "reason": "string" }
        }
      }
    }
  }
}"#;

        let catalog = super::parse_nextest_list(json).unwrap();

        let mut names: Vec<_> = catalog
            .tests
            .iter()
            .map(|test| test.key.name.as_str())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["explicitly_selected_ignored", "kept"]);
        let explicit = catalog
            .find("crate", "explicitly_selected_ignored")
            .unwrap();
        assert!(explicit.ignored);
    }

    #[test]
    fn discovery_rejects_unsupported_target_kinds() {
        let json = r#"{
  "rust-build-meta": {
    "target-directory": "/tmp/target",
    "base-output-directories": ["debug"],
    "non-test-binaries": {},
    "build-script-out-dirs": {},
    "linked-paths": [],
    "target-platforms": [],
    "target-platform": null
  },
  "test-count": 1,
  "rust-suites": {
    "crate::example/demo": {
      "package-name": "crate",
      "binary-id": "crate::example/demo",
      "binary-name": "demo",
      "package-id": "path+file:///tmp/crate#crate@0.1.0",
      "kind": "example",
      "binary-path": "/tmp/target/debug/examples/demo",
      "build-platform": "target",
      "cwd": "/tmp/crate",
      "status": "listed",
      "testcases": {
        "same_name": {
          "kind": "test",
          "ignored": false,
          "filter-match": { "status": "matches" }
        }
      }
    }
  }
}"#;

        let error = super::parse_nextest_list(json).unwrap_err();

        assert!(error.to_string().contains("example"), "{error}");
    }

    #[test]
    fn discover_tests_writes_tool_config_and_runs_nextest_list() {
        let temp = tempdir().unwrap();
        let tool_config_path = temp.path().join("target/testsweeper/discovery.toml");
        let request = super::DiscoveryRequest {
            cargo_args: vec!["--workspace".to_owned(), "--all-features".to_owned()],
            cwd: temp.path().to_path_buf(),
            tool_config_path: tool_config_path.clone(),
        };
        let runner = FakeRunner::new(
            CommandOutput {
                status: 0,
                stdout: include_bytes!("../../tests/fixtures/nextest-list.json").to_vec(),
                stderr: Vec::new(),
                stdout_truncated: false,
                stderr_truncated: false,
            },
            move |spec| {
                assert_eq!(spec.program.to_string_lossy(), "cargo");
                assert_eq!(
                    spec.args
                        .iter()
                        .map(|arg| arg.to_string_lossy().into_owned())
                        .collect::<Vec<_>>(),
                    vec![
                        "nextest",
                        "list",
                        "--message-format",
                        "json",
                        "--profile",
                        "testsweeper",
                        "--tool-config-file",
                        &format!("testsweeper:{}", tool_config_path.display()),
                        "--workspace",
                        "--all-features",
                    ]
                );
            },
        );

        let catalog = super::discover_tests(&runner, &request).unwrap();
        let config = std::fs::read_to_string(&request.tool_config_path).unwrap();

        assert_eq!(catalog.tests.len(), 3);
        assert!(config.contains("[profile.testsweeper]"), "{config}");
        assert!(config.contains("fail-fast = false"), "{config}");
        assert!(config.contains("retries = 0"), "{config}");
    }

    #[test]
    fn discover_tests_parses_json_larger_than_the_diagnostic_capture_limit() {
        let temp = tempdir().unwrap();
        let mut value: serde_json::Value =
            serde_json::from_slice(include_bytes!("../../tests/fixtures/nextest-list.json"))
                .unwrap();
        let cases = value["rust-suites"]["crate"]["testcases"]
            .as_object_mut()
            .unwrap();
        for index in 0..12_000 {
            cases.insert(
                format!("large_case_{index:05}_{}", "x".repeat(64)),
                serde_json::json!({
                    "kind": "test",
                    "ignored": false,
                    "filter-match": { "status": "matches" }
                }),
            );
        }
        cases.insert(
            "zz_tail_case".to_owned(),
            serde_json::json!({
                "kind": "test",
                "ignored": false,
                "filter-match": { "status": "matches" }
            }),
        );
        let stdout = serde_json::to_vec(&value).unwrap();
        assert!(stdout.len() > MAX_CAPTURE_BYTES);
        let runner = FakeRunner::new(
            CommandOutput {
                status: 0,
                stdout,
                stderr: Vec::new(),
                stdout_truncated: false,
                stderr_truncated: false,
            },
            |spec| assert_eq!(spec.stdout_capture, StdoutCapture::Full),
        );
        let request = super::DiscoveryRequest {
            cargo_args: Vec::new(),
            cwd: temp.path().to_path_buf(),
            tool_config_path: temp.path().join("discovery.toml"),
        };

        let catalog = super::discover_tests(&runner, &request).unwrap();

        assert!(
            catalog
                .tests
                .iter()
                .any(|test| test.key.name == "zz_tail_case")
        );
    }

    type CommandCheck = Box<dyn FnMut(&CommandSpec) + Send>;

    struct FakeRunner {
        output: CommandOutput,
        check: Mutex<CommandCheck>,
    }

    impl FakeRunner {
        fn new<F>(output: CommandOutput, check: F) -> Self
        where
            F: FnMut(&CommandSpec) + Send + 'static,
        {
            Self {
                output,
                check: Mutex::new(Box::new(check)),
            }
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, ProcessError> {
            (self.check.lock().unwrap())(spec);
            Ok(self.output.clone())
        }
    }

    #[allow(dead_code)]
    fn _empty_env() -> BTreeMap<std::ffi::OsString, std::ffi::OsString> {
        BTreeMap::new()
    }
}
