use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::Path;

use crate::model::TestKey;
use crate::process::{CommandRunner, CommandSpec, ProcessError, StdoutCapture};
use crate::rust::discovery::DiscoveredTest;
use crate::rust::mutants::GeneratedMutant;
use crate::rust::mutate_scratch::ScratchWorkspace;
use crate::store::MutantOutcome;

#[derive(Debug, thiserror::Error)]
pub enum MutateRunError {
    #[error(transparent)]
    Process(#[from] ProcessError),
    #[error("failed to apply mutant {mutant_id:?}: {source}")]
    Apply {
        mutant_id: String,
        #[source]
        source: crate::rust::mutate_scratch::ScratchError,
    },
    #[error("failed to write nextest tool config for mutant {mutant_id:?}: {source}")]
    ToolConfig {
        mutant_id: String,
        #[source]
        source: std::io::Error,
    },
    #[error("build failed for mutant {mutant_id:?}: {stderr}")]
    BuildFailed { mutant_id: String, stderr: String },
}

/// Nextest tool-config namespace used for `--tool-config-file`. Duplicated
/// from `collector.rs`/`baseline.rs` (see the note above `write_one_test_tool_config`).
const TOOL_NAME: &str = "testsweeper";
const TOOL_PROFILE: &str = "testsweeper";

pub fn build_command(scratch_root: &Path, cargo_args: &[String]) -> CommandSpec {
    let mut args = vec!["build".to_owned(), "--tests".to_owned()];
    args.extend(cargo_args.iter().cloned());
    CommandSpec {
        program: OsString::from("cargo"),
        args: args.into_iter().map(OsString::from).collect(),
        cwd: scratch_root.to_path_buf(),
        env: BTreeMap::new(),
        stdout_capture: StdoutCapture::Bounded,
    }
}

// `target_selectors` in `collector.rs` is private (`fn`, not `pub(crate)`) and
// this crate has an established pattern of duplicating small, pure,
// state-free helpers per module rather than widening visibility for reuse
// (see `TOOL_NAME`/`TOOL_PROFILE`/`toml_string`, each independently defined
// in both `baseline.rs` and `collector.rs`). Following that precedent here
// rather than introducing the crate's first `pub(crate)` fn in `collector.rs`.
pub fn single_test_command(
    scratch_root: &Path,
    cargo_args: &[String],
    tool_config_path: &Path,
    test: &DiscoveredTest,
) -> CommandSpec {
    let mut args = vec![
        "nextest".to_owned(),
        "run".to_owned(),
        "--profile".to_owned(),
        TOOL_PROFILE.to_owned(),
        "--no-fail-fast".to_owned(),
        "--tool-config-file".to_owned(),
        format!("{TOOL_NAME}:{}", tool_config_path.display()),
        "--package".to_owned(),
        test.key.package_id.clone(),
    ];
    match test.key.target_kind.as_str() {
        "lib" | "proc-macro" => args.push("--lib".to_owned()),
        "bin" => {
            args.push("--bin".to_owned());
            args.push(test.key.target_name.clone());
        }
        "test" => {
            args.push("--test".to_owned());
            args.push(test.key.target_name.clone());
        }
        _ => {}
    }
    args.extend(cargo_args.iter().cloned());
    args.push("--".to_owned());
    args.push(test.key.name.clone());
    args.push("--exact".to_owned());
    CommandSpec {
        program: OsString::from("cargo"),
        args: args.into_iter().map(OsString::from).collect(),
        cwd: scratch_root.to_path_buf(),
        env: BTreeMap::new(),
        stdout_capture: StdoutCapture::Bounded,
    }
}

/// Minimal nextest profile for a single-test mutation run: no coverage
/// settings, JUnit output only. This is `write_one_test_tool_config` from
/// `collector.rs`, which is private there; duplicated locally for the same
/// reason `single_test_command` duplicates `target_selectors` above rather
/// than reuse -- no existing shared/`pub(crate)` seam for it in this crate.
fn write_one_test_tool_config(path: &Path, junit_path: &Path) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(parent) = junit_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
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

/// Duplicated from `collector.rs`'s private `toml_string` (already
/// independently duplicated a second time in `baseline.rs`); see the note
/// above `write_one_test_tool_config`.
fn toml_string(path: &Path) -> String {
    let mut escaped = String::with_capacity(path.as_os_str().len() + 2);
    escaped.push('"');
    for ch in path.to_string_lossy().chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    escaped
}

pub fn run_mutant(
    runner: &dyn CommandRunner,
    scratch: &ScratchWorkspace,
    mutant: &GeneratedMutant,
    candidates: &[DiscoveredTest],
    cargo_args: &[String],
    tool_config_dir: &Path,
) -> Result<Vec<(TestKey, MutantOutcome)>, MutateRunError> {
    scratch
        .apply(&mutant.diff)
        .map_err(|source| MutateRunError::Apply {
            mutant_id: mutant.mutant_id.clone(),
            source,
        })?;

    // Everything from here on runs inside this closure so that, regardless
    // of which step errors (build failure, a bad tool-config write, a
    // process error from `runner.run`), the `scratch.revert` below always
    // runs before `run_mutant` returns. No early `return` from the outer
    // function is allowed before revert.
    let run_result = (|| -> Result<Vec<(TestKey, MutantOutcome)>, MutateRunError> {
        let build_output = runner.run(&build_command(&scratch.root, cargo_args))?;
        if !build_output.success() {
            return Err(MutateRunError::BuildFailed {
                mutant_id: mutant.mutant_id.clone(),
                stderr: String::from_utf8_lossy(&build_output.stderr).into_owned(),
            });
        }

        // Every candidate is run against this one build, unconditionally --
        // no early exit on the first kill. Stopping early would bias later
        // candidates' results by which candidate happened to run first
        // (they'd simply never be run), which is a hard global constraint
        // for this feature.
        let mut results = Vec::with_capacity(candidates.len());
        for test in candidates {
            let tool_config_path =
                tool_config_dir.join(format!("{}.toml", sanitize(&test.key.name)));
            let junit_path =
                tool_config_dir.join(format!("{}-junit.xml", sanitize(&test.key.name)));
            write_one_test_tool_config(&tool_config_path, &junit_path).map_err(|source| {
                MutateRunError::ToolConfig {
                    mutant_id: mutant.mutant_id.clone(),
                    source,
                }
            })?;
            let output = runner.run(&single_test_command(
                &scratch.root,
                cargo_args,
                &tool_config_path,
                test,
            ))?;
            let outcome = if output.success() {
                MutantOutcome::Survived
            } else {
                MutantOutcome::Killed
            };
            results.push((test.key.clone(), outcome));
        }
        Ok(results)
    })();

    scratch
        .revert(&mutant.diff)
        .map_err(|source| MutateRunError::Apply {
            mutant_id: mutant.mutant_id.clone(),
            source,
        })?;

    run_result
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|ch| if ch.is_alphanumeric() { ch } else { '_' })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use crate::model::BuildPlatform;
    use crate::process::CommandOutput;

    use super::*;

    struct FakeRunner {
        // Maps a joined args string prefix to a canned success/failure.
        build_should_succeed: bool,
        failing_tests: Vec<String>, // test names that should "fail" (mutant killed)
        erroring_tests: Vec<String>, // test names whose run should return a ProcessError
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl FakeRunner {
        fn new(build_should_succeed: bool, failing_tests: Vec<String>) -> Self {
            FakeRunner {
                build_should_succeed,
                failing_tests,
                erroring_tests: Vec::new(),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, ProcessError> {
            let args = spec
                .args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            self.calls.lock().unwrap().push(args.clone());

            if args.contains(&"build".to_owned()) {
                let status = if self.build_should_succeed { 0 } else { 1 };
                return Ok(CommandOutput {
                    status,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                });
            }

            // `nextest run ... -- <test_name> --exact`
            let test_name = args.last().and_then(|_| {
                args.iter()
                    .rposition(|a| a == "--exact")
                    .and_then(|i| args.get(i - 1))
            });
            if test_name.is_some_and(|name| self.erroring_tests.contains(name)) {
                return Err(ProcessError::Spawn {
                    command: "cargo nextest run".to_owned(),
                    source: std::io::Error::other("simulated spawn failure"),
                });
            }
            let killed = test_name.is_some_and(|name| self.failing_tests.contains(name));
            Ok(CommandOutput {
                status: if killed { 1 } else { 0 },
                stdout: Vec::new(),
                stderr: Vec::new(),
                stdout_truncated: false,
                stderr_truncated: false,
            })
        }
    }

    fn discovered(name: &str) -> DiscoveredTest {
        DiscoveredTest {
            key: TestKey {
                package_id: "pkg".to_owned(),
                target_kind: "lib".to_owned(),
                target_name: "suite".to_owned(),
                binary_id: "suite".to_owned(),
                name: name.to_owned(),
                build_platform: BuildPlatform::Host,
            },
            binary_path: std::path::PathBuf::from("/tmp/suite"),
            cwd: std::path::PathBuf::from("/tmp"),
            ignored: false,
        }
    }

    fn a_mutant() -> GeneratedMutant {
        GeneratedMutant {
            mutant_id: "m1".to_owned(),
            file: "src/lib.rs".to_owned(),
            span: crate::rust::SourceSpan::new(1, 1, 1, 1),
            genre: "FnValue".to_owned(),
            diff: "--- src/lib.rs\n+++ src/lib.rs\n@@ -1 +1 @@\n-x\n+y\n".to_owned(),
        }
    }

    /// `ScratchWorkspace::prepare` rejects a scratch root nested inside the
    /// source root (Task 8's path-traversal guard), so source and scratch
    /// must be independent temp dirs rather than siblings under one `temp`.
    /// Returns the two `TempDir` guards (must stay alive for the test's
    /// duration) plus the prepared `ScratchWorkspace`.
    fn prepare_scratch() -> (tempfile::TempDir, tempfile::TempDir, ScratchWorkspace) {
        let source_temp = tempfile::tempdir().unwrap();
        let scratch_temp = tempfile::tempdir().unwrap();
        std::fs::write(
            source_temp.path().join("Cargo.toml"),
            "[package]\nname=\"x\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(source_temp.path().join("src")).unwrap();
        std::fs::write(source_temp.path().join("src/lib.rs"), "x\n").unwrap();
        let scratch =
            ScratchWorkspace::prepare(source_temp.path(), &scratch_temp.path().join("scratch"))
                .unwrap();
        (source_temp, scratch_temp, scratch)
    }

    #[test]
    fn single_test_command_selects_the_testsweeper_profile() {
        // The tool config written by `write_one_test_tool_config` defines a
        // `[profile.testsweeper]` section; without `--profile testsweeper`
        // nextest runs under its default profile instead and the tool
        // config's settings (retries, junit path, report-skipped) are never
        // applied. `FakeRunner`-based tests only check exit codes, so they
        // can't catch this regression -- assert directly on the constructed
        // args instead.
        let spec = single_test_command(
            Path::new("/scratch"),
            &[],
            Path::new("/scratch/config/some_test.toml"),
            &discovered("some_test"),
        );
        let args = spec
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        let profile_flag_index = args
            .iter()
            .position(|a| a == "--profile")
            .expect("single_test_command must pass --profile");
        assert_eq!(
            args.get(profile_flag_index + 1).map(String::as_str),
            Some(TOOL_PROFILE),
            "single_test_command must select the testsweeper profile defined by \
             write_one_test_tool_config, matching collector.rs's \
             nextest_run_command/validation_nextest_command pattern"
        );
    }

    #[test]
    fn every_candidate_is_tested_not_just_until_the_first_kill() {
        let (_source_temp, scratch_temp, scratch) = prepare_scratch();

        let runner = FakeRunner::new(true, vec!["kills_it".to_owned()]);
        let candidates = vec![discovered("kills_it"), discovered("does_not_kill_it")];
        let tool_config_dir = scratch_temp.path().join("config");

        let results = run_mutant(
            &runner,
            &scratch,
            &a_mutant(),
            &candidates,
            &[],
            &tool_config_dir,
        )
        .unwrap();

        assert_eq!(
            results.len(),
            2,
            "both candidates must be tested, not just until the first kill"
        );
        assert!(results.contains(&(discovered("kills_it").key, MutantOutcome::Killed)));
        assert!(results.contains(&(discovered("does_not_kill_it").key, MutantOutcome::Survived)));

        // The scratch copy must be clean (mutation reverted) once run_mutant returns.
        assert_eq!(
            std::fs::read_to_string(scratch.root.join("src/lib.rs")).unwrap(),
            "x\n"
        );
    }

    #[test]
    fn scratch_is_reverted_even_when_the_build_fails() {
        let (_source_temp, scratch_temp, scratch) = prepare_scratch();

        let runner = FakeRunner::new(false, Vec::new());
        let candidates = vec![discovered("some_test")];
        let tool_config_dir = scratch_temp.path().join("config");

        let error = run_mutant(
            &runner,
            &scratch,
            &a_mutant(),
            &candidates,
            &[],
            &tool_config_dir,
        )
        .unwrap_err();

        assert!(
            matches!(error, MutateRunError::BuildFailed { .. }),
            "expected BuildFailed, got {error:?}"
        );
        // No candidate should have been run at all -- the build never succeeded.
        assert!(
            runner
                .calls
                .lock()
                .unwrap()
                .iter()
                .all(|call| !call.contains(&"nextest".to_owned())),
            "no test should run against a mutant that failed to build"
        );
        // The mutation must still be reverted even though the build failed.
        assert_eq!(
            std::fs::read_to_string(scratch.root.join("src/lib.rs")).unwrap(),
            "x\n",
            "scratch workspace must be reverted even when the build fails"
        );
    }

    #[test]
    fn scratch_is_reverted_even_when_a_test_run_errors() {
        let (_source_temp, scratch_temp, scratch) = prepare_scratch();

        let mut runner = FakeRunner::new(true, Vec::new());
        runner.erroring_tests = vec!["boom".to_owned()];
        let candidates = vec![discovered("boom"), discovered("never_reached")];
        let tool_config_dir = scratch_temp.path().join("config");

        let error = run_mutant(
            &runner,
            &scratch,
            &a_mutant(),
            &candidates,
            &[],
            &tool_config_dir,
        )
        .unwrap_err();

        assert!(
            matches!(error, MutateRunError::Process(_)),
            "expected Process error, got {error:?}"
        );
        // The mutation must still be reverted even though a test run errored
        // partway through the candidate loop.
        assert_eq!(
            std::fs::read_to_string(scratch.root.join("src/lib.rs")).unwrap(),
            "x\n",
            "scratch workspace must be reverted even when a test run errors"
        );
    }
}
