use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Instant;

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use thiserror::Error;

use crate::model::{Outcome, TestObservation};
use crate::process::{CommandRunner, CommandSpec, ProcessError, StdoutCapture};
use crate::rust::filterset::portfolio_filterset;

use super::discovery::TestCatalog;

const TOOL_NAME: &str = "testsweeper";
const TOOL_PROFILE: &str = "testsweeper";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BaselineRequest {
    pub cargo_args: Vec<String>,
    pub cwd: PathBuf,
    pub tool_config_path: PathBuf,
    pub junit_path: PathBuf,
    pub catalog: TestCatalog,
}

impl BaselineRequest {
    pub fn nextest_command(&self) -> CommandSpec {
        let mut args = vec![
            "nextest".to_owned(),
            "run".to_owned(),
            "--profile".to_owned(),
            TOOL_PROFILE.to_owned(),
            "--no-fail-fast".to_owned(),
            "--tool-config-file".to_owned(),
            format!("{TOOL_NAME}:{}", self.tool_config_path.display()),
        ];
        args.extend(self.cargo_args.iter().cloned());
        cargo_command(args, &self.cwd)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BaselineStatus {
    Complete,
    Incomplete,
}

#[derive(Clone, Debug)]
pub struct BaselineResult {
    pub observations: Vec<TestObservation>,
    pub missing: Vec<crate::model::TestKey>,
    pub wall_time_ms: u64,
    pub status: BaselineStatus,
}

impl BaselineResult {
    pub fn all_selected_passed(&self) -> bool {
        self.missing.is_empty()
            && self
                .observations
                .iter()
                .all(|observation| observation.outcome == Outcome::Passed)
    }
}

#[derive(Debug, Error)]
pub enum BaselineError {
    #[error("failed to write testsweeper nextest config: {0}")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Process(#[from] ProcessError),
    #[error("failed to parse nextest JUnit XML: {0}")]
    Xml(#[from] quick_xml::Error),
    #[error("failed to decode XML attribute: {0}")]
    Attr(#[from] quick_xml::events::attributes::AttrError),
    #[error("`{command}` reported `{status}` and did not produce a readable baseline report")]
    MissingJunit { command: String, status: i32 },
    #[error(
        "baseline JUnit report referenced `{binary_id}::{test_name}`, which was not present in the discovery catalog"
    )]
    UnknownTest {
        binary_id: String,
        test_name: String,
    },
    #[error("baseline JUnit report was missing a `<testsuite name>` attribute")]
    MissingSuiteName,
    #[error("baseline JUnit report was missing a `<testcase name>` attribute")]
    MissingCaseName,
    #[error("baseline JUnit report had an invalid `time` value `{value}`")]
    InvalidDuration { value: String },
}

pub fn run_baseline(
    runner: &dyn CommandRunner,
    request: &BaselineRequest,
) -> Result<BaselineResult, BaselineError> {
    write_tool_config(&request.tool_config_path, request)?;

    let started = Instant::now();
    let spec = request.nextest_command();
    let output = runner.run(&spec)?;
    let wall_time_ms = started.elapsed().as_millis().try_into().unwrap_or(u64::MAX);

    let junit_bytes = std::fs::read(&request.junit_path).map_err(|error| {
        if output.success() {
            BaselineError::Io(error)
        } else {
            BaselineError::MissingJunit {
                command: spec.display(),
                status: output.status,
            }
        }
    })?;

    let mut result = parse_junit(&junit_bytes, &request.catalog)?;
    result.wall_time_ms = wall_time_ms;
    result.status = if output.success() && result.all_selected_passed() {
        BaselineStatus::Complete
    } else {
        BaselineStatus::Incomplete
    };

    Ok(result)
}

pub fn write_tool_config(path: &Path, request: &BaselineRequest) -> Result<(), BaselineError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(parent) = request.junit_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let selected = request.catalog.selected_keys().cloned().collect::<Vec<_>>();

    std::fs::write(
        path,
        format!(
            "[profile.{TOOL_PROFILE}]\n\
fail-fast = false\n\
retries = 0\n\
default-filter = {}\n\
\n\
[profile.{TOOL_PROFILE}.junit]\n\
path = {}\n\
store-success-output = false\n\
store-failure-output = true\n\
report-skipped = \"none\"\n",
            toml_string_value(&portfolio_filterset(&selected)),
            toml_string(&request.junit_path),
        ),
    )?;

    Ok(())
}

pub fn parse_junit(bytes: &[u8], catalog: &TestCatalog) -> Result<BaselineResult, BaselineError> {
    let mut reader = Reader::from_reader(bytes);
    reader.config_mut().trim_text(true);

    let mut observations = Vec::new();
    let mut seen = BTreeSet::new();
    let mut suite_name: Option<String> = None;
    let mut current_case: Option<PendingCase> = None;
    let mut buf = Vec::new();

    loop {
        match reader.read_event_into(&mut buf)? {
            Event::Start(event) => match event.name().as_ref() {
                b"testsuite" => {
                    suite_name = Some(
                        attribute_string(reader.decoder(), &event, b"name")?
                            .ok_or(BaselineError::MissingSuiteName)?,
                    );
                }
                b"testcase" => {
                    let binary_id = suite_name.clone().ok_or(BaselineError::MissingSuiteName)?;
                    current_case = Some(PendingCase::new(
                        binary_id,
                        attribute_string(reader.decoder(), &event, b"name")?
                            .ok_or(BaselineError::MissingCaseName)?,
                        parse_duration_ms(attribute_string(reader.decoder(), &event, b"time")?)?,
                    )?);
                }
                b"failure" | b"error" | b"skipped" => {
                    if let Some(case) = &mut current_case {
                        case.note_status(&event, event.name().as_ref(), reader.decoder())?;
                    }
                }
                _ => {}
            },
            Event::Empty(event) => match event.name().as_ref() {
                b"testsuite" => {
                    suite_name = None;
                }
                b"testcase" => {
                    let binary_id = suite_name.clone().ok_or(BaselineError::MissingSuiteName)?;
                    let pending = PendingCase::new(
                        binary_id,
                        attribute_string(reader.decoder(), &event, b"name")?
                            .ok_or(BaselineError::MissingCaseName)?,
                        parse_duration_ms(attribute_string(reader.decoder(), &event, b"time")?)?,
                    )?;
                    finalize_case(pending, catalog, &mut observations, &mut seen)?;
                }
                b"failure" | b"error" | b"skipped" => {
                    if let Some(case) = &mut current_case {
                        case.note_status(&event, event.name().as_ref(), reader.decoder())?;
                    }
                }
                _ => {}
            },
            Event::End(event) => match event.name().as_ref() {
                b"testsuite" => suite_name = None,
                b"testcase" => {
                    let pending = current_case.take().ok_or(BaselineError::MissingCaseName)?;
                    finalize_case(pending, catalog, &mut observations, &mut seen)?;
                }
                _ => {}
            },
            Event::Eof => break,
            _ => {}
        }

        buf.clear();
    }

    let missing = catalog
        .selected_keys()
        .filter(|key| !seen.contains(*key))
        .cloned()
        .collect::<Vec<_>>();
    let status = if missing.is_empty()
        && observations
            .iter()
            .all(|observation| observation.outcome == Outcome::Passed)
    {
        BaselineStatus::Complete
    } else {
        BaselineStatus::Incomplete
    };

    Ok(BaselineResult {
        observations,
        missing,
        wall_time_ms: 0,
        status,
    })
}

fn finalize_case(
    pending: PendingCase,
    catalog: &TestCatalog,
    observations: &mut Vec<TestObservation>,
    seen: &mut BTreeSet<crate::model::TestKey>,
) -> Result<(), BaselineError> {
    let Some(discovered) = catalog.find(&pending.binary_id, &pending.test_name) else {
        return Err(BaselineError::UnknownTest {
            binary_id: pending.binary_id,
            test_name: pending.test_name,
        });
    };

    let observation = TestObservation {
        key: discovered.key.clone(),
        outcome: pending.outcome,
        duration_ms: pending.duration_ms,
        instrumented_duration_ms: None,
        signals: BTreeMap::new(),
    };
    seen.insert(observation.key.clone());
    observations.push(observation);
    Ok(())
}

fn attribute_string(
    decoder: quick_xml::encoding::Decoder,
    event: &BytesStart<'_>,
    key: &[u8],
) -> Result<Option<String>, BaselineError> {
    for attribute in event.attributes() {
        let attribute = attribute?;
        if attribute.key.as_ref() == key {
            return Ok(Some(
                attribute.decode_and_unescape_value(decoder)?.into_owned(),
            ));
        }
    }

    Ok(None)
}

fn parse_duration_ms(value: Option<String>) -> Result<u64, BaselineError> {
    let Some(value) = value else {
        return Ok(0);
    };

    let seconds: f64 = value.parse().map_err(|_| BaselineError::InvalidDuration {
        value: value.clone(),
    })?;
    if !seconds.is_finite() || seconds < 0.0 {
        return Err(BaselineError::InvalidDuration { value });
    }

    Ok((seconds * 1000.0).round() as u64)
}

fn toml_string(path: &Path) -> String {
    toml_string_value(&path.to_string_lossy())
}

fn toml_string_value(value: &str) -> String {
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

#[derive(Clone, Debug)]
struct PendingCase {
    binary_id: String,
    test_name: String,
    duration_ms: u64,
    outcome: Outcome,
}

impl PendingCase {
    fn new(binary_id: String, test_name: String, duration_ms: u64) -> Result<Self, BaselineError> {
        Ok(Self {
            binary_id,
            test_name,
            duration_ms,
            outcome: Outcome::Passed,
        })
    }

    fn note_status(
        &mut self,
        event: &BytesStart<'_>,
        tag: &[u8],
        decoder: quick_xml::encoding::Decoder,
    ) -> Result<(), BaselineError> {
        self.outcome = match tag {
            b"skipped" => Outcome::Skipped,
            b"failure" | b"error" if status_looks_like_timeout(event, decoder)? => {
                Outcome::TimedOut
            }
            b"failure" | b"error" => Outcome::Failed,
            _ => self.outcome,
        };
        Ok(())
    }
}

fn status_looks_like_timeout(
    event: &BytesStart<'_>,
    decoder: quick_xml::encoding::Decoder,
) -> Result<bool, BaselineError> {
    for key in [b"message".as_slice(), b"type".as_slice()] {
        if let Some(value) = attribute_string(decoder, event, key)?
            && value.to_ascii_lowercase().contains("timeout")
        {
            return Ok(true);
        }
    }

    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Mutex;

    use tempfile::tempdir;

    use crate::model::{BuildPlatform, TestKey};
    use crate::process::{CommandOutput, CommandRunner, CommandSpec, ProcessError};

    fn catalog() -> super::TestCatalog {
        super::super::discovery::parse_nextest_list(include_str!(
            "../../tests/fixtures/nextest-list.json"
        ))
        .unwrap()
    }

    #[test]
    fn baseline_maps_junit_suite_name_to_binary_id() {
        let result = super::parse_junit(
            include_bytes!("../../tests/fixtures/baseline-junit.xml"),
            &catalog(),
        )
        .unwrap();

        assert_eq!(result.observations[0].duration_ms, 125);
        assert_eq!(result.observations[0].key.binary_id, "crate::integration");
    }

    #[test]
    fn baseline_marks_missing_selected_tests_incomplete() {
        let result = super::parse_junit(
            include_bytes!("../../tests/fixtures/baseline-junit.xml"),
            &catalog(),
        )
        .unwrap();

        assert!(!result.all_selected_passed());
        assert_eq!(result.status, super::BaselineStatus::Incomplete);
        assert_eq!(result.missing.len(), 1);
        assert_eq!(result.missing[0].name, "lib_only");
    }

    #[test]
    fn baseline_rejects_unknown_tests_from_junit() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run">
  <testsuite name="crate::integration">
    <testcase name="missing_case" time="0.001"/>
  </testsuite>
</testsuites>"#;

        let error = super::parse_junit(xml, &catalog()).unwrap_err();

        assert!(error.to_string().contains("missing_case"), "{error}");
    }

    #[test]
    fn baseline_rejects_unknown_skipped_tests_from_junit() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run">
  <testsuite name="crate::integration">
    <testcase name="missing_case" time="0.001">
      <skipped message="Skipped: ignored by default"/>
    </testcase>
  </testsuite>
</testsuites>"#;

        let error = super::parse_junit(xml, &catalog()).unwrap_err();

        assert!(error.to_string().contains("missing_case"), "{error}");
    }

    #[test]
    fn baseline_unescapes_xml_identities_before_matching_catalog() {
        for (name, xml, expected_key) in [
            (
                "escaped suite and testcase names",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run">
  <testsuite name="crate &amp; integration">
    <testcase name="same &lt;case&gt; &quot;quoted&quot;" classname="crate &amp; integration" time="0.125"/>
  </testsuite>
</testsuites>"#,
                escaped_catalog().tests[0].key.clone(),
            ),
            (
                "plain suite and testcase names",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run">
  <testsuite name="crate::integration">
    <testcase name="same_name" classname="crate::integration" time="0.125"/>
  </testsuite>
</testsuites>"#,
                catalog()
                    .find("crate::integration", "same_name")
                    .unwrap()
                    .key
                    .clone(),
            ),
        ] {
            let parsed = if name == "escaped suite and testcase names" {
                super::parse_junit(xml.as_bytes(), &escaped_catalog())
            } else {
                super::parse_junit(xml.as_bytes(), &catalog())
            }
            .unwrap_or_else(|error| panic!("{name}: {error}"));

            assert_eq!(parsed.observations[0].key, expected_key, "{name}");
        }
    }

    #[test]
    fn write_tool_config_records_junit_path() {
        let temp = tempdir().unwrap();
        let request = baseline_request(temp.path());

        super::write_tool_config(&request.tool_config_path, &request).unwrap();
        let config = std::fs::read_to_string(&request.tool_config_path).unwrap();

        assert!(config.contains("[profile.testsweeper]"), "{config}");
        assert!(config.contains("[profile.testsweeper.junit]"), "{config}");
        assert!(
            config.contains(&request.junit_path.display().to_string()),
            "{config}"
        );
        assert!(config.contains("report-skipped = \"none\""), "{config}");
    }

    #[test]
    fn run_baseline_parses_junit_even_when_nextest_exits_nonzero() {
        let temp = tempdir().unwrap();
        let request = baseline_request(temp.path());
        std::fs::create_dir_all(request.junit_path.parent().unwrap()).unwrap();
        std::fs::write(
            &request.junit_path,
            include_bytes!("../../tests/fixtures/baseline-junit.xml"),
        )
        .unwrap();

        let tool_config_arg = format!("testsweeper:{}", request.tool_config_path.display());
        let runner = FakeRunner::new(
            CommandOutput {
                status: 1,
                stdout: Vec::new(),
                stderr: b"test failure".to_vec(),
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
                        "run",
                        "--profile",
                        "testsweeper",
                        "--no-fail-fast",
                        "--tool-config-file",
                        tool_config_arg.as_str(),
                        "--workspace",
                    ]
                );
            },
        );

        let result = super::run_baseline(&runner, &request).unwrap();

        assert_eq!(result.status, super::BaselineStatus::Incomplete);
        assert_eq!(result.observations.len(), 2);
        assert!(result.wall_time_ms < 60_000);
    }

    fn baseline_request(root: &Path) -> super::BaselineRequest {
        super::BaselineRequest {
            cargo_args: vec!["--workspace".to_owned()],
            cwd: root.to_path_buf(),
            tool_config_path: root.join("target/testsweeper/campaigns/campaign/tool-config.toml"),
            junit_path: root.join("target/testsweeper/campaigns/campaign/baseline.xml"),
            catalog: catalog(),
        }
    }

    fn escaped_catalog() -> super::TestCatalog {
        super::TestCatalog {
            tests: vec![super::super::discovery::DiscoveredTest {
                key: TestKey {
                    package_id: "path+file:///tmp/crate#crate@0.1.0".to_owned(),
                    target_kind: "test".to_owned(),
                    target_name: "integration".to_owned(),
                    binary_id: "crate & integration".to_owned(),
                    name: "same <case> \"quoted\"".to_owned(),
                    build_platform: BuildPlatform::Target,
                },
                binary_path: "/tmp/target/debug/deps/integration".into(),
                cwd: "/tmp/crate".into(),
                ignored: false,
            }],
        }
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
}
