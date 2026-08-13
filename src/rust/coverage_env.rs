use std::collections::BTreeMap;
use std::ffi::OsString;

use thiserror::Error;

pub type CoverageEnvironment = BTreeMap<String, String>;

#[derive(Debug, Error)]
pub enum CoverageEnvironmentError {
    #[error("show-env line {line} was not an `export NAME=VALUE` assignment")]
    InvalidLine { line: usize },
    #[error("show-env line {line} used invalid environment variable name `{name}`")]
    InvalidName { line: usize, name: String },
    #[error("show-env line {line} duplicated environment variable `{name}`")]
    DuplicateName { line: usize, name: String },
    #[error("show-env line {line} value for `{name}` was not one shell word")]
    InvalidValue { line: usize, name: String },
    #[error("show-env line {line} could not be parsed as shell words: {source}")]
    ShellWords {
        line: usize,
        #[source]
        source: shell_words::ParseError,
    },
}

pub fn parse_show_env(text: &str) -> Result<CoverageEnvironment, CoverageEnvironmentError> {
    let mut environment = CoverageEnvironment::new();

    for (index, raw_line) in text.lines().enumerate() {
        let line_number = index + 1;
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Some(assignment) = line.strip_prefix("export ") else {
            return Err(CoverageEnvironmentError::InvalidLine { line: line_number });
        };
        let Some((name, value)) = assignment.split_once('=') else {
            return Err(CoverageEnvironmentError::InvalidLine { line: line_number });
        };
        if !valid_name(name) {
            return Err(CoverageEnvironmentError::InvalidName {
                line: line_number,
                name: name.to_owned(),
            });
        }
        if environment.contains_key(name) {
            return Err(CoverageEnvironmentError::DuplicateName {
                line: line_number,
                name: name.to_owned(),
            });
        }
        let parsed =
            shell_words::split(value).map_err(|source| CoverageEnvironmentError::ShellWords {
                line: line_number,
                source,
            })?;
        let [parsed_value] = parsed.as_slice() else {
            return Err(CoverageEnvironmentError::InvalidValue {
                line: line_number,
                name: name.to_owned(),
            });
        };
        environment.insert(name.to_owned(), parsed_value.clone());
    }

    Ok(environment)
}

pub(crate) fn env_to_os(environment: &CoverageEnvironment) -> BTreeMap<OsString, OsString> {
    environment
        .iter()
        .map(|(key, value)| (OsString::from(key), OsString::from(value)))
        .collect()
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    matches!(first, 'A'..='Z' | '_') && chars.all(|ch| matches!(ch, 'A'..='Z' | '0'..='9' | '_'))
}

#[cfg(test)]
mod tests {
    use super::parse_show_env;

    #[test]
    fn parses_export_lines_without_executing_them() {
        let text =
            "export RUSTFLAGS='-C instrument-coverage'\nexport LLVM_COV='/tool dir/llvm-cov'\n";
        let env = parse_show_env(text).unwrap();
        assert_eq!(env["RUSTFLAGS"], "-C instrument-coverage");
        assert_eq!(env["LLVM_COV"], "/tool dir/llvm-cov");
    }

    #[test]
    fn rejects_commands_and_duplicate_keys() {
        assert!(parse_show_env("touch /tmp/bad").is_err());
        assert!(parse_show_env("export A='1'\nexport A='2'").is_err());
    }
}
