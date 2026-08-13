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
    #[error(
        "could not run test {test:?} against mutant {mutant_id:?}: `cargo nextest run` exited \
         with status {status} (a run that fails tests exits {NEXTEST_TEST_RUN_FAILED}), so this \
         is a harness failure, not a mutant outcome: {stderr}"
    )]
    TestRunFailed {
        mutant_id: String,
        test: String,
        status: i32,
        stderr: String,
    },
}

/// `cargo nextest run`'s exit code when the run completed but some test
/// failed -- the only non-zero status that means "this mutant was killed".
/// Any other non-zero status (101 for a build or setup error, 4 for no tests
/// matched, ...) means the run never produced a verdict, and scoring it as a
/// kill would silently credit every candidate test for a broken harness.
const NEXTEST_TEST_RUN_FAILED: i32 = 100;

/// Nextest's own per-test slow-timeout, written into the generated
/// `[profile.testsweeper]` config (see `write_one_test_tool_config`). A
/// mutation is an arbitrary small change to the source -- turning a loop's
/// exit condition into something that's never true is exactly the kind of
/// change mutation testing exists to try, and a test that exercises that
/// code would otherwise hang forever with nothing to stop it.
///
/// This is deliberately nextest's own timeout, not just `run_with_timeout`
/// below: `cargo nextest run` spawns the actual test binary as its own
/// child, one process level below the `cargo` process `SystemRunner` spawns
/// directly. Killing only the direct child (what `run_with_timeout` can see)
/// leaves that grandchild running as an orphan, still spinning -- trading a
/// visible hang for an invisible, permanent CPU leak. Nextest manages its
/// own child correctly and terminates it outright once this period elapses
/// (`terminate-after = 1`), which is both the reliable fix and, since
/// nextest's own clock starts when the test itself starts (not the earlier
/// cargo/nextest build-and-list overhead this profile also pays), the more
/// accurate one.
const NEXTEST_SLOW_TIMEOUT_SECS: u64 = 45;

/// Backstop for `runner.run_with_timeout` around the whole `cargo nextest
/// run` invocation, in case nextest's own `terminate-after` above doesn't
/// fire (nextest itself wedged, not the test) -- set comfortably above
/// `NEXTEST_SLOW_TIMEOUT_SECS` so nextest's own termination is what normally
/// resolves a hang. A test that doesn't finish in this long either way is
/// treated as killed (see the call site): hanging is itself an observable
/// difference from the original, terminating behavior, so the mutant did not
/// survive undetected.
const CANDIDATE_TEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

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
        package_spec(&test.key.package_id),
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

/// Converts cargo's fully-qualified package id into a location-independent
/// `name@version` package spec.
///
/// `TestKey::package_id` is what nextest reports for the *real* workspace:
/// `path+file:///absolute/path#name@version` for a path dependency. Mutation
/// testing builds and runs in a scratch *copy* of the workspace at a
/// different absolute path, where that spec matches no package at all —
/// cargo then fails with "package ID specification ... did not match any
/// packages" before running a single test. Since every such failure is a
/// non-zero exit, it would otherwise be scored as "mutant killed" for every
/// candidate. The `name@version` form identifies the same package in either
/// location.
fn package_spec(package_id: &str) -> String {
    let Some((url, fragment)) = package_id.rsplit_once('#') else {
        return package_id.to_owned();
    };
    if fragment.contains('@') {
        return fragment.to_owned();
    }
    // Cargo elides the name when it equals the directory name:
    // `path+file:///absolute/path/name#version`.
    match url.rsplit_once('/') {
        Some((_, name)) if !name.is_empty() => format!("{name}@{fragment}"),
        _ => package_id.to_owned(),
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
slow-timeout = {{ period = \"{NEXTEST_SLOW_TIMEOUT_SECS}s\", terminate-after = 1 }}\n\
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
            let run = runner.run_with_timeout(
                &single_test_command(&scratch.root, cargo_args, &tool_config_path, test),
                CANDIDATE_TEST_TIMEOUT,
            );
            let outcome = match run {
                Ok(output) if output.status == 0 => MutantOutcome::Survived,
                Ok(output) if output.status == NEXTEST_TEST_RUN_FAILED => MutantOutcome::Killed,
                // Hanging is itself an observable difference from the
                // original code's (terminating, in reasonable time)
                // behavior, so this candidate caught the mutant.
                Err(ProcessError::TimedOut { .. }) => MutantOutcome::Killed,
                Ok(output) => {
                    return Err(MutateRunError::TestRunFailed {
                        mutant_id: mutant.mutant_id.clone(),
                        test: test.key.name.clone(),
                        status: output.status,
                        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                    });
                }
                Err(error) => return Err(error.into()),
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
        harness_error_tests: Vec<String>, // test names whose run exits 101 (could not run)
        timing_out_tests: Vec<String>, // test names that should simulate a hang
        calls: Mutex<Vec<Vec<String>>>,
        run_with_timeout_calls: Mutex<Vec<std::time::Duration>>,
    }

    impl FakeRunner {
        fn new(build_should_succeed: bool, failing_tests: Vec<String>) -> Self {
            FakeRunner {
                build_should_succeed,
                failing_tests,
                erroring_tests: Vec::new(),
                harness_error_tests: Vec::new(),
                timing_out_tests: Vec::new(),
                calls: Mutex::new(Vec::new()),
                run_with_timeout_calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl CommandRunner for FakeRunner {
        fn run_with_timeout(
            &self,
            spec: &CommandSpec,
            timeout: std::time::Duration,
        ) -> Result<CommandOutput, ProcessError> {
            // Overridden (not left as the trait's default passthrough to
            // `run`) so tests can assert the call site actually goes through
            // the bounded path -- the default would make this test pass even
            // if `run_mutant` were reverted to plain `runner.run(...)`.
            self.run_with_timeout_calls.lock().unwrap().push(timeout);
            self.run(spec)
        }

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
            if test_name.is_some_and(|name| self.timing_out_tests.contains(name)) {
                return Err(ProcessError::TimedOut {
                    command: "cargo nextest run".to_owned(),
                    timeout: CANDIDATE_TEST_TIMEOUT,
                });
            }
            let killed = test_name.is_some_and(|name| self.failing_tests.contains(name));
            let harness_error =
                test_name.is_some_and(|name| self.harness_error_tests.contains(name));
            Ok(CommandOutput {
                status: match (killed, harness_error) {
                    (_, true) => 101,
                    (true, _) => NEXTEST_TEST_RUN_FAILED,
                    _ => 0,
                },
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
    fn generated_tool_config_terminates_a_hanging_test_via_nextest_itself() {
        // A killed direct child (the `cargo` process run_with_timeout can
        // see) leaves a hung *test binary* running -- it's nextest's own
        // grandchild, one process level further down, and nextest is the
        // only thing that can reach it correctly. slow-timeout with
        // terminate-after is what actually closes that gap; assert it's
        // really in the generated config, not just documented in a comment.
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("some_test.toml");
        let junit_path = temp.path().join("some_test-junit.xml");

        write_one_test_tool_config(&config_path, &junit_path).unwrap();
        let contents = std::fs::read_to_string(&config_path).unwrap();

        assert!(
            contents.contains(&format!(
                "slow-timeout = {{ period = \"{NEXTEST_SLOW_TIMEOUT_SECS}s\", terminate-after = 1 }}"
            )),
            "generated tool config must set slow-timeout/terminate-after so nextest \
             terminates a hung test itself, not just the outer cargo process: {contents}"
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
    fn a_candidate_that_times_out_is_scored_as_killed_not_a_hard_error() {
        // A mutation can turn a previously-terminating test into one that
        // hangs forever (e.g. breaking a loop's exit condition) -- without
        // this, one such mutant would block the whole mutate run
        // indefinitely. Hanging is itself an observable behavioral
        // difference, so it counts as a kill, not a harness failure, and
        // (critically) it must not abort the loop over the remaining
        // candidates.
        let (_source_temp, scratch_temp, scratch) = prepare_scratch();

        let mut runner = FakeRunner::new(true, Vec::new());
        runner.timing_out_tests = vec!["hangs_forever".to_owned()];
        let candidates = vec![discovered("hangs_forever"), discovered("finishes_fine")];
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
            "a timed-out candidate must not stop the remaining candidates from running"
        );
        assert!(results.contains(&(discovered("hangs_forever").key, MutantOutcome::Killed)));
        assert!(results.contains(&(discovered("finishes_fine").key, MutantOutcome::Survived)));

        // The scratch copy must still be reverted even though this mutant's
        // run included a simulated timeout.
        assert_eq!(
            std::fs::read_to_string(scratch.root.join("src/lib.rs")).unwrap(),
            "x\n"
        );

        // Pins the call site itself, not just the outcome mapping: this must
        // fail if run_mutant is ever changed back to plain `runner.run(...)`,
        // since the default `run_with_timeout` would otherwise make this
        // test pass for the wrong reason.
        let timeout_calls = runner.run_with_timeout_calls.lock().unwrap();
        assert_eq!(
            timeout_calls.len(),
            candidates.len(),
            "every candidate must go through run_with_timeout, not run"
        );
        assert!(timeout_calls.iter().all(|&t| t == CANDIDATE_TEST_TIMEOUT));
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
    fn packages_are_selected_by_a_location_independent_spec() {
        // Mutation testing runs in a *copy* of the workspace at a different
        // path, so cargo's fully-qualified `path+file:///abs/path#name@version`
        // package id -- which is what nextest reports and what `TestKey`
        // stores -- resolves to nothing there ("package ID specification ...
        // did not match any packages"). Every test run would then fail for
        // that reason alone and be scored as a kill.
        let mut test = discovered("some_test");
        test.key.package_id = "path+file:///real/source/suite#suite@0.1.0".to_owned();
        let spec = single_test_command(
            Path::new("/scratch"),
            &[],
            Path::new("/scratch/config/some_test.toml"),
            &test,
        );
        let args = spec
            .args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        let package_index = args
            .iter()
            .position(|a| a == "--package")
            .expect("single_test_command must pass --package");
        assert_eq!(
            args.get(package_index + 1).map(String::as_str),
            Some("suite@0.1.0")
        );
    }

    #[test]
    fn package_specs_handle_cargos_name_elided_form() {
        // Cargo omits the package name from the fragment when it matches the
        // directory name: `path+file:///abs/path/name#version`.
        assert_eq!(
            package_spec("path+file:///real/source/suite#0.1.0"),
            "suite@0.1.0"
        );
        assert_eq!(
            package_spec("registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0"),
            "serde@1.0.0"
        );
        assert_eq!(package_spec("bare-name"), "bare-name");
    }

    #[test]
    fn a_test_command_that_could_not_run_is_an_error_not_a_kill() {
        // nextest exits 100 when a test run genuinely fails (mutant killed)
        // and 101 when it could not run the tests at all (build/setup error).
        // Treating the latter as a kill would silently score every test as
        // perfect whenever the harness itself is broken.
        let (_source_temp, scratch_temp, scratch) = prepare_scratch();

        let mut runner = FakeRunner::new(true, Vec::new());
        runner.harness_error_tests = vec!["cannot_run".to_owned()];
        let candidates = vec![discovered("cannot_run")];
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
            matches!(error, MutateRunError::TestRunFailed { status: 101, .. }),
            "expected TestRunFailed, got {error:?}"
        );
        assert_eq!(
            std::fs::read_to_string(scratch.root.join("src/lib.rs")).unwrap(),
            "x\n",
            "scratch workspace must be reverted even when a test run cannot execute"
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
