use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct ScratchWorkspace {
    pub root: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum ScratchError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("failed to apply mutant diff:\n{0}")]
    ApplyFailed(String),
    #[error("failed to revert mutant diff:\n{0}")]
    RevertFailed(String),
}

impl ScratchWorkspace {
    pub fn prepare(source_root: &Path, scratch_root: &Path) -> Result<Self, ScratchError> {
        if scratch_root.exists() {
            std::fs::remove_dir_all(scratch_root)?;
        }
        std::fs::create_dir_all(scratch_root)?;
        copy_tree(source_root, scratch_root)?;
        Ok(Self {
            root: scratch_root.to_path_buf(),
        })
    }

    fn marker_path(&self) -> PathBuf {
        self.root.join(".testsweeper-mutate-applied")
    }

    pub fn apply(&self, diff: &str) -> Result<(), ScratchError> {
        let sanitized = sanitize_diff_header(diff)?;
        let patch = diffy::Patch::from_str(&sanitized)
            .map_err(|error| ScratchError::ApplyFailed(error.to_string()))?;
        let file_path = self.root.join(patch_target_path(diff)?);
        let original = std::fs::read_to_string(&file_path)?;
        let patched = diffy::apply(&original, &patch)
            .map_err(|error| ScratchError::ApplyFailed(error.to_string()))?;
        std::fs::write(self.marker_path(), diff)?;
        std::fs::write(&file_path, patched)?;
        Ok(())
    }

    pub fn revert(&self, diff: &str) -> Result<(), ScratchError> {
        let sanitized = sanitize_diff_header(diff)?;
        let patch = diffy::Patch::from_str(&sanitized)
            .map_err(|error| ScratchError::RevertFailed(error.to_string()))?;
        let file_path = self.root.join(patch_target_path(diff)?);
        let mutated = std::fs::read_to_string(&file_path)?;
        let original = diffy::apply(&mutated, &patch.reverse())
            .map_err(|error| ScratchError::RevertFailed(error.to_string()))?;
        std::fs::write(&file_path, original)?;
        let marker = self.marker_path();
        if marker.exists() {
            std::fs::remove_file(marker)?;
        }
        Ok(())
    }

    /// Call at the start of every `mutate` invocation, before applying any
    /// new mutant: if a previous run was interrupted mid-mutant, the marker
    /// file (written by `apply`, removed by `revert`) still has the diff
    /// that was left applied. Revert it before continuing.
    pub fn recover_if_dirty(&self) -> Result<(), ScratchError> {
        let marker = self.marker_path();
        if !marker.exists() {
            return Ok(());
        }
        let diff = std::fs::read_to_string(&marker)?;
        self.revert(&diff)
    }
}

fn patch_target_path(diff: &str) -> Result<PathBuf, ScratchError> {
    // cargo-mutants' diffs use "--- file\n+++ replace ... with ..." headers
    // (see tests/fixtures/cargo-mutants-list.json) -- the file path is the
    // first line after "--- ".
    diff.lines()
        .next()
        .and_then(|line| line.strip_prefix("--- "))
        .map(PathBuf::from)
        .ok_or_else(|| {
            ScratchError::ApplyFailed(format!("could not find file path in diff header: {diff:?}"))
        })
}

/// cargo-mutants puts a human-readable description of the mutation (e.g.
/// `replace classify -> &'static str with ""`) in the `+++` header line
/// instead of a real file path. `diffy::Patch::from_str` parses that line
/// as a strict unified-diff filename and rejects characters like `"` that
/// require quoting (see `tests/fixtures/cargo-mutants-list.json` for real
/// examples). Since `diffy::apply` never reads the header text -- only the
/// hunks -- it's safe to replace the `+++` line with the same path used on
/// the `---` line before handing the diff to diffy.
fn sanitize_diff_header(diff: &str) -> Result<String, ScratchError> {
    let mut lines = diff.splitn(3, '\n');
    let original_header = lines.next().unwrap_or_default();
    let target = original_header.strip_prefix("--- ").ok_or_else(|| {
        ScratchError::ApplyFailed(format!("could not find file path in diff header: {diff:?}"))
    })?;
    let modified_header_present = lines.next().is_some();
    if !modified_header_present {
        return Err(ScratchError::ApplyFailed(format!(
            "diff is missing a '+++' header line: {diff:?}"
        )));
    }
    let rest = lines.next().unwrap_or_default();
    Ok(format!("{original_header}\n+++ {target}\n{rest}"))
}

fn copy_tree(source: &Path, dest: &Path) -> Result<(), ScratchError> {
    for entry in walkdir::WalkDir::new(source).min_depth(1) {
        let entry = entry.map_err(std::io::Error::from)?;
        let relative = entry
            .path()
            .strip_prefix(source)
            .expect("walkdir yields paths under source");
        if relative.components().next().is_some_and(|component| {
            matches!(
                component.as_os_str().to_str(),
                Some("target") | Some(".git")
            )
        }) {
            continue;
        }
        let target_path = dest.join(relative);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&target_path)?;
        } else if entry.file_type().is_file() {
            if let Some(parent) = target_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(entry.path(), &target_path)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_copies_the_source_tree_excluding_target() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        std::fs::create_dir_all(source.path().join("src")).unwrap();
        std::fs::write(source.path().join("src/lib.rs"), "pub fn x() {}\n").unwrap();
        std::fs::create_dir_all(source.path().join("target/debug")).unwrap();
        std::fs::write(source.path().join("target/debug/junk"), "build output").unwrap();

        let scratch_parent = tempfile::tempdir().unwrap();
        let scratch =
            ScratchWorkspace::prepare(source.path(), &scratch_parent.path().join("scratch"))
                .unwrap();

        assert!(scratch.root.join("Cargo.toml").is_file());
        assert!(scratch.root.join("src/lib.rs").is_file());
        assert!(!scratch.root.join("target/debug/junk").exists());
    }

    #[test]
    fn apply_then_revert_restores_the_original_file() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        std::fs::create_dir_all(source.path().join("src")).unwrap();
        let original = "pub fn x() -> bool { true }\n";
        std::fs::write(source.path().join("src/lib.rs"), original).unwrap();

        let scratch_parent = tempfile::tempdir().unwrap();
        let scratch =
            ScratchWorkspace::prepare(source.path(), &scratch_parent.path().join("scratch"))
                .unwrap();

        let diff = "--- src/lib.rs\n+++ src/lib.rs\n@@ -1 +1 @@\n-pub fn x() -> bool { true }\n+pub fn x() -> bool { false }\n";

        scratch.apply(diff).unwrap();
        let mutated = std::fs::read_to_string(scratch.root.join("src/lib.rs")).unwrap();
        assert!(mutated.contains("false"));

        scratch.revert(diff).unwrap();
        let reverted = std::fs::read_to_string(scratch.root.join("src/lib.rs")).unwrap();
        assert_eq!(reverted, original);
    }

    #[test]
    fn recover_if_dirty_is_a_noop_on_a_clean_scratch_copy() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        let scratch_parent = tempfile::tempdir().unwrap();
        let scratch =
            ScratchWorkspace::prepare(source.path(), &scratch_parent.path().join("scratch"))
                .unwrap();

        scratch.recover_if_dirty().unwrap(); // must not error when there's no marker file
    }

    #[test]
    fn recover_if_dirty_reverts_a_leftover_applied_diff() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        std::fs::create_dir_all(source.path().join("src")).unwrap();
        let original = "pub fn x() -> bool { true }\n";
        std::fs::write(source.path().join("src/lib.rs"), original).unwrap();

        let scratch_parent = tempfile::tempdir().unwrap();
        let scratch =
            ScratchWorkspace::prepare(source.path(), &scratch_parent.path().join("scratch"))
                .unwrap();
        let diff = "--- src/lib.rs\n+++ src/lib.rs\n@@ -1 +1 @@\n-pub fn x() -> bool { true }\n+pub fn x() -> bool { false }\n";
        scratch.apply(diff).unwrap();
        // Simulate a crash: don't call revert.

        // A fresh handle on the same root, as a resumed `mutate` run would have:
        let resumed = ScratchWorkspace {
            root: scratch.root.clone(),
        };
        resumed.recover_if_dirty().unwrap();

        let recovered = std::fs::read_to_string(scratch.root.join("src/lib.rs")).unwrap();
        assert_eq!(recovered, original);
    }

    /// Regression test for the real diff header format cargo-mutants emits
    /// (`--- src/lib.rs\n+++ replace ... with ...`), captured in the Task 4
    /// fixture. Confirms `patch_target_path` and `diffy` handle the real
    /// format, not just the simplified diffs used above.
    #[test]
    fn apply_then_revert_handles_the_real_cargo_mutants_diff_format() {
        let fixture_list = include_str!("../../tests/fixtures/cargo-mutants-list.json");
        let mutants: serde_json::Value = serde_json::from_str(fixture_list).unwrap();
        let diff = mutants[0]["diff"].as_str().unwrap();
        assert!(diff.starts_with("--- src/lib.rs\n+++ replace"));

        let source = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(source.path().join("src")).unwrap();
        let original = include_str!("../../tests/fixtures/workspace/src/lib.rs");
        std::fs::write(source.path().join("src/lib.rs"), original).unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();

        let scratch_parent = tempfile::tempdir().unwrap();
        let scratch =
            ScratchWorkspace::prepare(source.path(), &scratch_parent.path().join("scratch"))
                .unwrap();

        scratch.apply(diff).unwrap();
        let mutated = std::fs::read_to_string(scratch.root.join("src/lib.rs")).unwrap();
        assert_ne!(mutated, original);

        scratch.revert(diff).unwrap();
        let reverted = std::fs::read_to_string(scratch.root.join("src/lib.rs")).unwrap();
        assert_eq!(reverted, original);
    }
}
