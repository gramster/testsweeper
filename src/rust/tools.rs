use std::collections::BTreeMap;
use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::process::{CommandOutput, CommandRunner, CommandSpec, ProcessError, StdoutCapture};

const NIGHTLY_TOOLCHAIN: &str = "nightly";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DoctorOptions {
    pub branch: bool,
    pub mutants: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DoctorReport {
    pub ready: bool,
    pub os: String,
    pub rustc_version: String,
    pub nextest_version: String,
    pub llvm_cov_version: String,
    pub branch_requested: bool,
    pub cargo_mutants_version: String,
    pub mutants_requested: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ToolVersions {
    pub(crate) rustc: String,
    pub(crate) nextest: String,
    pub(crate) llvm_cov: String,
}

impl DoctorReport {
    pub fn render(&self) -> String {
        let branch_status = if self.branch_requested {
            format!("ready (`cargo +{NIGHTLY_TOOLCHAIN} llvm-cov --help` exposes `--branch`)")
        } else {
            "not requested".to_owned()
        };
        let mutants_status = if self.mutants_requested {
            format!("ready ({})", first_line(&self.cargo_mutants_version))
        } else {
            "not requested".to_owned()
        };

        [
            "testsweeper doctor: ready".to_owned(),
            format!("platform: {}", self.os),
            format!("rustc: {}", first_line(&self.rustc_version)),
            format!(
                "cargo-nextest: {} (supports `--tool-config-file`)",
                first_line(&self.nextest_version)
            ),
            format!(
                "cargo-llvm-cov: {} (supports `show-env --sh`)",
                first_line(&self.llvm_cov_version)
            ),
            format!("branch coverage: {branch_status}"),
            format!("cargo-mutants: {mutants_status}"),
        ]
        .join("\n")
    }
}

#[derive(Debug, Error)]
pub enum DoctorError {
    #[error("testsweeper doctor supports only Linux and macOS; detected `{os}`")]
    UnsupportedOs { os: String },
    #[error(
        "internal error: failed to determine the current working directory.\nhelp: Run testsweeper from an existing readable directory.\ndetails: {details}"
    )]
    CurrentDirectory { details: String },
    #[error("`{command}` is unavailable.\nhelp: {hint}\ndetails: {details}")]
    ToolUnavailable {
        command: String,
        hint: String,
        details: String,
    },
    #[error(
        "`{command}` exited with status {status}.\nhelp: {hint}\nstdout:\n{stdout}\nstderr:\n{stderr}"
    )]
    CommandFailed {
        command: String,
        status: i32,
        hint: String,
        stdout: String,
        stderr: String,
    },
    #[error("`{command}` does not advertise required capability `{token}`.\nhelp: {hint}")]
    MissingCapability {
        command: String,
        token: &'static str,
        hint: String,
    },
    #[error(transparent)]
    Process(#[from] ProcessError),
}

pub fn doctor(
    runner: &dyn CommandRunner,
    options: DoctorOptions,
) -> Result<DoctorReport, DoctorError> {
    let cwd = env::current_dir().map_err(current_dir_error)?;

    doctor_in(runner, options, env::consts::OS, &cwd, NIGHTLY_TOOLCHAIN)
}

pub(crate) fn probe_tool_versions(
    runner: &dyn CommandRunner,
    cwd: &Path,
) -> Result<ToolVersions, DoctorError> {
    let rustc = require_success(runner, command("rustc", ["-vV"], cwd))?;
    let nextest = require_success(runner, command("cargo", ["nextest", "--version"], cwd))?;
    let llvm_cov = require_success(runner, command("cargo", ["llvm-cov", "--version"], cwd))?;

    Ok(ToolVersions {
        rustc: normalize_output(&rustc.stdout),
        nextest: normalize_output(&nextest.stdout),
        llvm_cov: normalize_output(&llvm_cov.stdout),
    })
}

fn doctor_in(
    runner: &dyn CommandRunner,
    options: DoctorOptions,
    os: &str,
    cwd: &Path,
    nightly_toolchain: &str,
) -> Result<DoctorReport, DoctorError> {
    require_supported_os(os)?;

    let rustc = require_success(runner, command("rustc", ["-vV"], cwd))?;
    require_llvm_tools(runner, cwd, None)?;
    let nextest_version = require_success(runner, command("cargo", ["nextest", "--version"], cwd))?;
    let nextest_help =
        require_success(runner, command("cargo", ["nextest", "run", "--help"], cwd))?;
    require_token(
        &nextest_help.stdout,
        "--tool-config-file",
        "cargo nextest run --help",
        "Install or update cargo-nextest until `cargo nextest run --help` lists `--tool-config-file`.",
    )?;

    let llvm_cov_version =
        require_success(runner, command("cargo", ["llvm-cov", "--version"], cwd))?;
    let show_env_help = require_success(
        runner,
        command("cargo", ["llvm-cov", "show-env", "--help"], cwd),
    )?;
    require_token(
        &show_env_help.stdout,
        "--sh",
        "cargo llvm-cov show-env --help",
        "Install or update cargo-llvm-cov until `cargo llvm-cov show-env --help` lists `--sh`.",
    )?;

    if options.branch {
        let branch_help = require_success(
            runner,
            cargo_command(
                [
                    format!("+{nightly_toolchain}"),
                    "llvm-cov".to_owned(),
                    "--help".to_owned(),
                ],
                cwd,
            ),
        )?;
        require_token(
            &branch_help.stdout,
            "--branch",
            &format!("cargo +{nightly_toolchain} llvm-cov --help"),
            &format!(
                "Install the `{nightly_toolchain}` toolchain and update cargo-llvm-cov until `cargo +{nightly_toolchain} llvm-cov --help` lists `--branch`."
            ),
        )?;
        require_llvm_tools(runner, cwd, Some(nightly_toolchain))?;
    }

    let cargo_mutants_version = if options.mutants {
        let mutants_version =
            require_success(runner, command("cargo", ["mutants", "--version"], cwd))?;
        normalize_output(&mutants_version.stdout)
    } else {
        String::new()
    };

    Ok(DoctorReport {
        ready: true,
        os: os.to_owned(),
        rustc_version: normalize_output(&rustc.stdout),
        nextest_version: normalize_output(&nextest_version.stdout),
        llvm_cov_version: normalize_output(&llvm_cov_version.stdout),
        branch_requested: options.branch,
        cargo_mutants_version,
        mutants_requested: options.mutants,
    })
}

fn require_supported_os(os: &str) -> Result<(), DoctorError> {
    match os {
        "linux" | "macos" => Ok(()),
        other => Err(DoctorError::UnsupportedOs {
            os: other.to_owned(),
        }),
    }
}

fn require_success(
    runner: &dyn CommandRunner,
    spec: CommandSpec,
) -> Result<CommandOutput, DoctorError> {
    let command = spec.display();
    match runner.run(&spec) {
        Ok(output) if output.success() => Ok(output),
        Ok(output) if cargo_subcommand_missing(&spec, &output) => {
            Err(DoctorError::ToolUnavailable {
                command,
                hint: install_hint(&spec),
                details: render_missing_tool_details(&output),
            })
        }
        Ok(output) => Err(DoctorError::CommandFailed {
            command,
            status: output.status,
            hint: install_hint(&spec),
            stdout: render_stream(&output.stdout, output.stdout_truncated),
            stderr: render_stream(&output.stderr, output.stderr_truncated),
        }),
        Err(ProcessError::Spawn { source, .. })
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Err(DoctorError::ToolUnavailable {
                command,
                hint: install_hint(&spec),
                details: source.to_string(),
            })
        }
        Err(error) => Err(DoctorError::Process(error)),
    }
}

fn require_token(
    output: &[u8],
    token: &'static str,
    command: &str,
    hint: &str,
) -> Result<(), DoctorError> {
    if String::from_utf8_lossy(output).contains(token) {
        Ok(())
    } else {
        Err(DoctorError::MissingCapability {
            command: command.to_owned(),
            token,
            hint: hint.to_owned(),
        })
    }
}

fn require_llvm_tools(
    runner: &dyn CommandRunner,
    cwd: &Path,
    toolchain: Option<&str>,
) -> Result<(), DoctorError> {
    let target_libdir = rustc_target_libdir(runner, cwd, toolchain, &BTreeMap::new())?;
    let llvm_bin_dir =
        llvm_bin_dir(&target_libdir).ok_or_else(|| DoctorError::ToolUnavailable {
            command: llvm_probe_command("llvm-tools-preview", toolchain),
            hint: llvm_tools_hint(toolchain),
            details: format!(
                "rustc reported target libdir `{}` without a sibling llvm-tools bin directory",
                target_libdir.display()
            ),
        })?;

    for tool in ["llvm-profdata", "llvm-cov"] {
        let output = require_success(
            runner,
            CommandSpec {
                program: llvm_tool_path(&llvm_bin_dir, tool),
                args: vec![OsString::from("--version")],
                cwd: cwd.to_path_buf(),
                env: BTreeMap::new(),
                stdout_capture: StdoutCapture::Bounded,
            },
        );
        if let Err(DoctorError::ToolUnavailable { details, .. }) = output {
            return Err(DoctorError::ToolUnavailable {
                command: llvm_probe_command(tool, toolchain),
                hint: llvm_tools_hint(toolchain),
                details,
            });
        }
        output?;
    }

    Ok(())
}

/// Resolves the target libdir `rustc` reports for `toolchain` (the active
/// toolchain when `None`), running the probe with `env` applied on top of
/// the inherited process environment. Shared by doctor's strict tool check
/// and the coverage collector's best-effort LLVM tool resolution, so the two
/// can never resolve a different rustc/toolchain than each other.
pub(crate) fn rustc_target_libdir(
    runner: &dyn CommandRunner,
    cwd: &Path,
    toolchain: Option<&str>,
    env: &BTreeMap<OsString, OsString>,
) -> Result<PathBuf, DoctorError> {
    let mut spec = match toolchain {
        Some(toolchain) => CommandSpec {
            program: OsString::from("rustc"),
            args: vec![
                OsString::from(format!("+{toolchain}")),
                OsString::from("--print"),
                OsString::from("target-libdir"),
            ],
            cwd: cwd.to_path_buf(),
            env: BTreeMap::new(),
            stdout_capture: StdoutCapture::Bounded,
        },
        None => command("rustc", ["--print", "target-libdir"], cwd),
    };
    spec.env = env.clone();

    let output = require_success(runner, spec)?;
    Ok(PathBuf::from(normalize_output(&output.stdout)))
}

pub(crate) fn llvm_bin_dir(target_libdir: &Path) -> Option<PathBuf> {
    target_libdir.parent().map(|parent| parent.join("bin"))
}

fn llvm_tool_path(bin_dir: &Path, tool: &str) -> OsString {
    bin_dir.join(tool).into_os_string()
}

fn llvm_probe_command(tool: &str, toolchain: Option<&str>) -> String {
    match toolchain {
        Some(toolchain) => format!("{tool} ({toolchain} toolchain)"),
        None => tool.to_owned(),
    }
}

fn llvm_tools_hint(toolchain: Option<&str>) -> String {
    match toolchain {
        Some(toolchain) => {
            format!("Install llvm-tools-preview for `{toolchain}`: rustup component add llvm-tools-preview --toolchain {toolchain}.")
        }
        None => "Install llvm-tools-preview for the active toolchain: rustup component add llvm-tools-preview.".to_owned(),
    }
}

fn current_dir_error(source: std::io::Error) -> DoctorError {
    DoctorError::CurrentDirectory {
        details: source.to_string(),
    }
}

fn cargo_subcommand_missing(spec: &CommandSpec, output: &CommandOutput) -> bool {
    if spec.program != "cargo" {
        return false;
    }

    let Some(subcommand) = cargo_subcommand(spec) else {
        return false;
    };

    let needle = format!("no such command: `{subcommand}`");
    String::from_utf8_lossy(&output.stderr).contains(&needle)
        || String::from_utf8_lossy(&output.stdout).contains(&needle)
}

fn cargo_subcommand(spec: &CommandSpec) -> Option<String> {
    spec.args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .find(|arg| !arg.starts_with('+'))
}

fn render_missing_tool_details(output: &CommandOutput) -> String {
    let stderr = render_stream(&output.stderr, output.stderr_truncated);
    if stderr != "<empty>" {
        return stderr;
    }

    let stdout = render_stream(&output.stdout, output.stdout_truncated);
    if stdout != "<empty>" {
        return stdout;
    }

    format!("command exited with status {}", output.status)
}

fn command<const N: usize>(program: &str, args: [&str; N], cwd: &Path) -> CommandSpec {
    CommandSpec {
        program: OsString::from(program),
        args: args.into_iter().map(OsString::from).collect(),
        cwd: cwd.to_path_buf(),
        env: BTreeMap::new(),
        stdout_capture: StdoutCapture::Bounded,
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

fn install_hint(spec: &CommandSpec) -> String {
    let program = spec.program.to_string_lossy();
    let args: Vec<String> = spec
        .args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    match (
        program.as_ref(),
        args.first().map(String::as_str),
        args.get(1).map(String::as_str),
    ) {
        ("rustc", _, _) => "Install Rust stable with rustup: https://rustup.rs/.".to_owned(),
        ("cargo", Some("nextest"), _) => {
            "Install or update cargo-nextest: cargo install cargo-nextest.".to_owned()
        }
        ("cargo", Some("llvm-cov"), _) => {
            "Install or update cargo-llvm-cov: cargo install cargo-llvm-cov.".to_owned()
        }
        ("cargo", Some("mutants"), _) => {
            "Install cargo-mutants: cargo install cargo-mutants --locked.".to_owned()
        }
        ("cargo", Some(toolchain), Some("llvm-cov")) if toolchain.starts_with('+') => format!(
            "Install the {} toolchain with rustup and update cargo-llvm-cov: rustup toolchain install {} && cargo install cargo-llvm-cov.",
            &toolchain[1..],
            &toolchain[1..]
        ),
        _ => format!(
            "Install the tool needed to run `{}` and retry.",
            spec.display()
        ),
    }
}

fn render_stream(bytes: &[u8], truncated: bool) -> String {
    let mut text = normalize_output(bytes);
    if text.is_empty() {
        text.push_str("<empty>");
    }
    if truncated {
        text.push_str("\n<truncated>");
    }
    text
}

fn normalize_output(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_owned()
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::env;
    use std::path::Path;
    use std::sync::Mutex;

    use crate::process::{CommandOutput, CommandRunner, CommandSpec, ProcessError};

    use super::{DoctorOptions, doctor, doctor_in};

    #[test]
    fn doctor_requires_stable_machine_readable_interfaces() {
        let runner = FakeRunner::from_outputs([
            ok(
                "rustc -vV",
                "rustc 1.90.0\nhost: x86_64-unknown-linux-gnu\n",
            ),
            ok(
                "rustc --print target-libdir",
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/lib\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata --version",
                "LLVM version 21.1.0\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov --version",
                "LLVM version 21.1.0\n",
            ),
            ok("cargo nextest --version", "cargo-nextest 0.9.140\n"),
            ok(
                "cargo nextest run --help",
                "--tool-config-file <TOOL:ABS_PATH>\n",
            ),
            ok("cargo llvm-cov --version", "cargo-llvm-cov 0.7.0\n"),
            ok("cargo llvm-cov show-env --help", "--sh\n"),
        ]);

        let report = doctor_in(
            &runner,
            DoctorOptions {
                branch: false,
                mutants: false,
            },
            "linux",
            Path::new("/tmp"),
            "nightly",
        )
        .unwrap();

        assert!(report.ready);
        assert_eq!(report.os, "linux");
        assert_eq!(
            report.rustc_version,
            "rustc 1.90.0\nhost: x86_64-unknown-linux-gnu"
        );
        assert_eq!(report.nextest_version, "cargo-nextest 0.9.140");
        assert_eq!(report.llvm_cov_version, "cargo-llvm-cov 0.7.0");
    }

    #[test]
    fn doctor_wrapper_uses_host_os_and_current_directory() {
        let cwd = env::current_dir().unwrap();
        let runner = FakeRunner::from_outputs([
            ok(
                "rustc -vV",
                "rustc 1.90.0\nhost: x86_64-unknown-linux-gnu\n",
            ),
            ok(
                "rustc --print target-libdir",
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/lib\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata --version",
                "LLVM version 21.1.0\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov --version",
                "LLVM version 21.1.0\n",
            ),
            ok("cargo nextest --version", "cargo-nextest 0.9.140\n"),
            ok(
                "cargo nextest run --help",
                "--tool-config-file <TOOL:ABS_PATH>\n",
            ),
            ok("cargo llvm-cov --version", "cargo-llvm-cov 0.7.0\n"),
            ok("cargo llvm-cov show-env --help", "--sh\n"),
        ])
        .expect_cwd(&cwd);

        let report = doctor(
            &runner,
            DoctorOptions {
                branch: false,
                mutants: false,
            },
        )
        .unwrap();

        assert_eq!(report.os, env::consts::OS);
    }

    #[test]
    fn doctor_rejects_unsupported_operating_systems() {
        let runner = FakeRunner::from_outputs([]);
        let error = doctor_in(
            &runner,
            DoctorOptions {
                branch: false,
                mutants: false,
            },
            "windows",
            Path::new("/tmp"),
            "nightly",
        )
        .unwrap_err();

        assert!(
            error.to_string().contains("supports only Linux and macOS"),
            "{error}"
        );
    }

    #[test]
    fn doctor_requires_nextest_tool_config_file_support() {
        let runner = FakeRunner::from_outputs([
            ok(
                "rustc -vV",
                "rustc 1.90.0\nhost: x86_64-unknown-linux-gnu\n",
            ),
            ok(
                "rustc --print target-libdir",
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/lib\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata --version",
                "LLVM version 21.1.0\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov --version",
                "LLVM version 21.1.0\n",
            ),
            ok("cargo nextest --version", "cargo-nextest 0.9.140\n"),
            ok(
                "cargo nextest run --help",
                "--help without stable machine output\n",
            ),
        ]);

        let error = doctor_in(
            &runner,
            DoctorOptions {
                branch: false,
                mutants: false,
            },
            "linux",
            Path::new("/tmp"),
            "nightly",
        )
        .unwrap_err();

        assert!(error.to_string().contains("--tool-config-file"), "{error}");
    }

    #[test]
    fn doctor_requires_llvm_cov_show_env_sh_support() {
        let runner = FakeRunner::from_outputs([
            ok(
                "rustc -vV",
                "rustc 1.90.0\nhost: x86_64-unknown-linux-gnu\n",
            ),
            ok(
                "rustc --print target-libdir",
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/lib\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata --version",
                "LLVM version 21.1.0\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov --version",
                "LLVM version 21.1.0\n",
            ),
            ok("cargo nextest --version", "cargo-nextest 0.9.140\n"),
            ok(
                "cargo nextest run --help",
                "--tool-config-file <TOOL:ABS_PATH>\n",
            ),
            ok("cargo llvm-cov --version", "cargo-llvm-cov 0.7.0\n"),
            ok("cargo llvm-cov show-env --help", "--json\n"),
        ]);

        let error = doctor_in(
            &runner,
            DoctorOptions {
                branch: false,
                mutants: false,
            },
            "linux",
            Path::new("/tmp"),
            "nightly",
        )
        .unwrap_err();

        assert!(error.to_string().contains("--sh"), "{error}");
    }

    #[test]
    fn doctor_requires_branch_capability_in_branch_mode() {
        let runner = FakeRunner::from_outputs([
            ok(
                "rustc -vV",
                "rustc 1.90.0\nhost: x86_64-unknown-linux-gnu\n",
            ),
            ok(
                "rustc --print target-libdir",
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/lib\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata --version",
                "LLVM version 21.1.0\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov --version",
                "LLVM version 21.1.0\n",
            ),
            ok("cargo nextest --version", "cargo-nextest 0.9.140\n"),
            ok(
                "cargo nextest run --help",
                "--tool-config-file <TOOL:ABS_PATH>\n",
            ),
            ok("cargo llvm-cov --version", "cargo-llvm-cov 0.7.0\n"),
            ok("cargo llvm-cov show-env --help", "--sh\n"),
            ok("cargo +nightly llvm-cov --help", "--summary-only\n"),
        ]);

        let error = doctor_in(
            &runner,
            DoctorOptions {
                branch: true,
                mutants: false,
            },
            "linux",
            Path::new("/tmp"),
            "nightly",
        )
        .unwrap_err();

        assert!(error.to_string().contains("--branch"), "{error}");
    }

    #[test]
    fn doctor_checks_cargo_mutants_when_requested() {
        let runner = FakeRunner::from_outputs([
            ok(
                "rustc -vV",
                "rustc 1.90.0\nhost: x86_64-unknown-linux-gnu\n",
            ),
            ok(
                "rustc --print target-libdir",
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/lib\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata --version",
                "LLVM version 21.1.0\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov --version",
                "LLVM version 21.1.0\n",
            ),
            ok("cargo nextest --version", "cargo-nextest 0.9.140\n"),
            ok(
                "cargo nextest run --help",
                "--tool-config-file <TOOL:ABS_PATH>\n",
            ),
            ok("cargo llvm-cov --version", "cargo-llvm-cov 0.7.0\n"),
            ok("cargo llvm-cov show-env --help", "--sh\n"),
            ok("cargo mutants --version", "cargo-mutants 25.3.1\n"),
        ]);

        let report = doctor_in(
            &runner,
            DoctorOptions {
                branch: false,
                mutants: true,
            },
            "linux",
            Path::new("/tmp"),
            "nightly",
        )
        .unwrap();

        assert!(report.ready);
        assert_eq!(report.cargo_mutants_version, "cargo-mutants 25.3.1");
        assert!(report.render().contains("cargo-mutants"), "{report:?}");
    }

    #[test]
    fn doctor_reports_missing_cargo_mutants_as_unavailable() {
        let runner = FakeRunner::from_outputs([
            ok(
                "rustc -vV",
                "rustc 1.90.0\nhost: x86_64-unknown-linux-gnu\n",
            ),
            ok(
                "rustc --print target-libdir",
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/lib\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata --version",
                "LLVM version 21.1.0\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov --version",
                "LLVM version 21.1.0\n",
            ),
            ok("cargo nextest --version", "cargo-nextest 0.9.140\n"),
            ok(
                "cargo nextest run --help",
                "--tool-config-file <TOOL:ABS_PATH>\n",
            ),
            ok("cargo llvm-cov --version", "cargo-llvm-cov 0.7.0\n"),
            ok("cargo llvm-cov show-env --help", "--sh\n"),
            missing_cargo_subcommand("cargo mutants --version", "mutants"),
        ]);

        let error = doctor_in(
            &runner,
            DoctorOptions {
                branch: false,
                mutants: true,
            },
            "linux",
            Path::new("/tmp"),
            "nightly",
        )
        .unwrap_err();

        assert!(
            matches!(error, super::DoctorError::ToolUnavailable { .. }),
            "{error:?}"
        );
        assert!(
            error
                .to_string()
                .contains("cargo install cargo-mutants --locked"),
            "{error}"
        );
    }

    #[test]
    fn doctor_reports_missing_cargo_nextest_as_unavailable() {
        let runner = FakeRunner::from_outputs([
            ok(
                "rustc -vV",
                "rustc 1.90.0\nhost: x86_64-unknown-linux-gnu\n",
            ),
            ok(
                "rustc --print target-libdir",
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/lib\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata --version",
                "LLVM version 21.1.0\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov --version",
                "LLVM version 21.1.0\n",
            ),
            missing_cargo_subcommand("cargo nextest --version", "nextest"),
        ]);

        let error = doctor_in(
            &runner,
            DoctorOptions {
                branch: false,
                mutants: false,
            },
            "linux",
            Path::new("/tmp"),
            "nightly",
        )
        .unwrap_err();

        assert!(
            matches!(error, super::DoctorError::ToolUnavailable { .. }),
            "{error:?}"
        );
        assert!(
            error.to_string().contains("cargo install cargo-nextest"),
            "{error}"
        );
    }

    #[test]
    fn doctor_reports_missing_cargo_llvm_cov_as_unavailable() {
        let runner = FakeRunner::from_outputs([
            ok(
                "rustc -vV",
                "rustc 1.90.0\nhost: x86_64-unknown-linux-gnu\n",
            ),
            ok(
                "rustc --print target-libdir",
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/lib\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata --version",
                "LLVM version 21.1.0\n",
            ),
            ok(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-cov --version",
                "LLVM version 21.1.0\n",
            ),
            ok("cargo nextest --version", "cargo-nextest 0.9.140\n"),
            ok(
                "cargo nextest run --help",
                "--tool-config-file <TOOL:ABS_PATH>\n",
            ),
            missing_cargo_subcommand("cargo llvm-cov --version", "llvm-cov"),
        ]);

        let error = doctor_in(
            &runner,
            DoctorOptions {
                branch: false,
                mutants: false,
            },
            "linux",
            Path::new("/tmp"),
            "nightly",
        )
        .unwrap_err();

        assert!(
            matches!(error, super::DoctorError::ToolUnavailable { .. }),
            "{error:?}"
        );
        assert!(
            error.to_string().contains("cargo install cargo-llvm-cov"),
            "{error}"
        );
    }

    #[test]
    fn current_directory_failures_are_internal_errors() {
        let error = super::current_dir_error(std::io::Error::other("directory vanished"));

        assert!(
            matches!(error, super::DoctorError::CurrentDirectory { .. }),
            "{error:?}"
        );
        assert!(
            error
                .to_string()
                .contains("internal error: failed to determine the current working directory"),
            "{error}"
        );
    }

    #[test]
    fn doctor_requires_llvm_tools_preview() {
        let runner = FakeRunner::from_outputs([
            ok(
                "rustc -vV",
                "rustc 1.90.0\nhost: x86_64-unknown-linux-gnu\n",
            ),
            ok(
                "rustc --print target-libdir",
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/lib\n",
            ),
            missing_binary(
                "/toolchains/stable/lib/rustlib/x86_64-unknown-linux-gnu/bin/llvm-profdata --version",
            ),
        ]);

        let error = doctor_in(
            &runner,
            DoctorOptions {
                branch: false,
                mutants: false,
            },
            "linux",
            Path::new("/tmp"),
            "nightly",
        )
        .unwrap_err();

        assert!(
            matches!(error, super::DoctorError::ToolUnavailable { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains("llvm-tools-preview"), "{error}");
    }

    fn ok(command: &'static str, stdout: &'static str) -> FakeOutput {
        FakeOutput {
            command,
            result: Ok(CommandOutput {
                status: 0,
                stdout: stdout.as_bytes().to_vec(),
                stderr: Vec::new(),
                stdout_truncated: false,
                stderr_truncated: false,
            }),
        }
    }

    fn missing_cargo_subcommand(command: &'static str, subcommand: &'static str) -> FakeOutput {
        FakeOutput {
            command,
            result: Ok(CommandOutput {
                status: 101,
                stdout: Vec::new(),
                stderr: format!("error: no such command: `{subcommand}`\n").into_bytes(),
                stdout_truncated: false,
                stderr_truncated: false,
            }),
        }
    }

    fn missing_binary(command: &'static str) -> FakeOutput {
        FakeOutput {
            command,
            result: Err(ProcessError::Spawn {
                command: command.to_owned(),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "No such file or directory",
                ),
            }),
        }
    }

    struct FakeRunner {
        outputs: Mutex<VecDeque<FakeOutput>>,
        expected_cwd: Option<std::path::PathBuf>,
    }

    impl FakeRunner {
        fn from_outputs<const N: usize>(outputs: [FakeOutput; N]) -> Self {
            Self {
                outputs: Mutex::new(outputs.into_iter().collect()),
                expected_cwd: None,
            }
        }

        fn expect_cwd(mut self, expected_cwd: &Path) -> Self {
            self.expected_cwd = Some(expected_cwd.to_path_buf());
            self
        }
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, spec: &CommandSpec) -> Result<CommandOutput, ProcessError> {
            if let Some(expected_cwd) = &self.expected_cwd {
                assert_eq!(&spec.cwd, expected_cwd);
            }
            let mut outputs = self.outputs.lock().unwrap();
            let next = outputs.pop_front().expect("unexpected command");
            assert_eq!(render(spec), next.command);
            next.result
        }
    }

    #[derive(Debug)]
    struct FakeOutput {
        command: &'static str,
        result: Result<CommandOutput, ProcessError>,
    }

    fn render(spec: &CommandSpec) -> String {
        let mut words = Vec::with_capacity(spec.args.len() + 1);
        words.push(spec.program.to_string_lossy().into_owned());
        words.extend(
            spec.args
                .iter()
                .map(|arg| arg.to_string_lossy().into_owned()),
        );
        words.join(" ")
    }
}
