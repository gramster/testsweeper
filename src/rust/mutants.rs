use std::path::Path;

use crate::process::{CommandSpec, StdoutCapture};
use crate::rust::SourceSpan;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeneratedMutant {
    pub mutant_id: String,
    pub file: String,
    pub span: SourceSpan,
    pub genre: String,
    pub diff: String,
}

#[derive(Debug, thiserror::Error)]
pub enum MutantListError {
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

#[derive(serde::Deserialize)]
struct RawMutant {
    diff: String,
    file: String,
    genre: String,
    name: String,
    span: RawSpan,
}

#[derive(serde::Deserialize)]
struct RawSpan {
    start: RawPosition,
    end: RawPosition,
}

#[derive(serde::Deserialize)]
struct RawPosition {
    line: u32,
    column: u32,
}

/// Parses `cargo mutants --list --json --diff` output into
/// [`GeneratedMutant`] records. `cargo-mutants`' own `span.start.column`
/// and `span.end.column` are already 1-based, unlike
/// `SourceSpan::from_line_columns`'s `to_one_based_u32` conversion (which
/// is specific to adjusting 0-based `proc_macro2` columns) -- so the raw
/// integers are read directly here rather than reusing that conversion.
pub fn parse_mutants_list(json: &[u8]) -> Result<Vec<GeneratedMutant>, MutantListError> {
    let raw: Vec<RawMutant> = serde_json::from_slice(json)?;
    Ok(raw
        .into_iter()
        .map(|mutant| GeneratedMutant {
            mutant_id: mutant.name,
            file: mutant.file.replace('\\', "/"),
            span: SourceSpan::new(
                mutant.span.start.line,
                mutant.span.start.column,
                mutant.span.end.line,
                mutant.span.end.column,
            ),
            genre: mutant.genre,
            diff: mutant.diff,
        })
        .collect())
}

pub fn list_mutants_command(cwd: &Path, package_globs: &[String]) -> CommandSpec {
    let mut args = vec![
        "mutants".to_owned(),
        "--list".to_owned(),
        "--json".to_owned(),
        "--diff".to_owned(),
        "--no-times".to_owned(),
    ];
    for glob in package_globs {
        args.push("-f".to_owned());
        args.push(glob.clone());
    }
    CommandSpec {
        program: std::ffi::OsString::from("cargo"),
        args: args.into_iter().map(std::ffi::OsString::from).collect(),
        cwd: cwd.to_path_buf(),
        env: std::collections::BTreeMap::new(),
        stdout_capture: StdoutCapture::Full,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_cargo_mutants_output() {
        let json = include_bytes!("../../tests/fixtures/cargo-mutants-list.json");
        let mutants = parse_mutants_list(json).unwrap();

        assert!(!mutants.is_empty());
        let first = &mutants[0];
        assert_eq!(
            first.mutant_id,
            "src/lib.rs:2:5: replace classify -> &'static str with \"\""
        );
        assert_eq!(first.file, "src/lib.rs");
        assert_eq!(first.genre, "FnValue");
        assert_eq!(first.span, SourceSpan::new(2, 5, 8, 6));
        assert!(first.diff.contains("+++ replace classify"));
    }

    #[test]
    fn rejects_malformed_json() {
        let result = parse_mutants_list(b"not json");
        assert!(result.is_err());
    }

    #[test]
    fn normalizes_windows_style_paths_to_forward_slashes() {
        let json = br#"[{
            "diff": "--- a\n+++ b\n",
            "file": "src\\lib.rs",
            "genre": "FnValue",
            "name": "src\\lib.rs:2:5: replace foo -> bool with true",
            "span": {"start": {"line": 2, "column": 5}, "end": {"line": 4, "column": 1}}
        }]"#;

        let mutants = parse_mutants_list(json).unwrap();

        assert_eq!(mutants[0].file, "src/lib.rs");
    }

    #[test]
    fn list_mutants_command_passes_globs_and_captures_full_stdout() {
        let cwd = Path::new("/workspace");
        let spec = list_mutants_command(cwd, &["crate-a/**".to_owned(), "crate-b/**".to_owned()]);

        assert_eq!(
            spec.display(),
            "cargo mutants --list --json --diff --no-times -f crate-a/** -f crate-b/**"
        );
        assert_eq!(spec.cwd, cwd);
        // Full (not Bounded) because a real workspace's mutant list can be
        // large -- see the MAX_CAPTURE_BYTES bounded-capture bug this same
        // codebase already hit for `llvm-cov export`'s output.
        assert_eq!(spec.stdout_capture, StdoutCapture::Full);
    }
}
