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
    #[error("invalid scratch workspace: {0}")]
    InvalidScratchRoot(String),
}

impl ScratchWorkspace {
    pub fn prepare(source_root: &Path, scratch_root: &Path) -> Result<Self, ScratchError> {
        if paths_overlap(source_root, scratch_root) {
            return Err(ScratchError::InvalidScratchRoot(format!(
                "scratch root must be a directory fully separate from the source root \
                 (source: {}, scratch: {})",
                source_root.display(),
                scratch_root.display()
            )));
        }
        // scratch_root's name is a predictable hash of the workspace path
        // (see mutate_scratch_root), and it lives under a shared, often
        // world-writable temp directory. Between the `remove_dir_all` below
        // and creating a fresh directory, the path briefly names nothing --
        // a window in which another local user could `mkdir` it first.
        // `create_dir` (not `create_dir_all`) is used deliberately: unlike
        // `create_dir_all`, which silently succeeds if something is already
        // there, a plain `create_dir` is a single atomic `mkdir` that fails
        // with `AlreadyExists` if it loses that race, so a planted directory
        // is never silently adopted as this process's own.
        if scratch_root.exists() {
            std::fs::remove_dir_all(scratch_root)?;
        }
        std::fs::create_dir(scratch_root)?;
        restrict_to_owner(scratch_root)?;
        copy_tree(source_root, scratch_root)?;
        Ok(Self {
            root: scratch_root.to_path_buf(),
        })
    }

    /// Reuses an existing scratch copy that was prepared from the same
    /// sources, or prepares a fresh one.
    ///
    /// `prepare` always wipes and re-copies, which throws away the scratch
    /// copy's own `target/` directory: every `mutate` invocation would pay a
    /// full cold rebuild, and -- worse -- the wipe destroys the very marker
    /// file `recover_if_dirty` exists to find, so an interrupted run's
    /// crash-recovery path could never actually fire. Reusing the copy keeps
    /// build caches warm across invocations and gives `recover_if_dirty`
    /// something to recover.
    ///
    /// Reuse is only safe while the copy still matches the sources the
    /// mutants' diffs were generated from, so the copy records an `identity`
    /// (the caller passes a fresh hash of the current source tree, which
    /// changes whenever the sources do). A copy whose recorded identity
    /// differs -- or that has none, e.g. one left by an older version -- is
    /// discarded and re-copied.
    ///
    /// `scratch_root`'s name is a predictable hash of the workspace path
    /// (see `mutate_scratch_root`) under a shared temp directory, so an
    /// existing directory there is untrusted until proven otherwise: it's
    /// only reused if it's a real directory (not a symlink another local
    /// user could have planted to redirect the copy/build elsewhere) with
    /// permissions restricted to this process's owner (see
    /// `restrict_to_owner`) -- anything else is discarded and re-copied
    /// exactly like a stale identity would be, never trusted as-is.
    pub fn prepare_or_reuse(
        source_root: &Path,
        scratch_root: &Path,
        identity: &str,
    ) -> Result<Self, ScratchError> {
        // Checked here too, not only inside `prepare`: the reuse path below
        // never calls `prepare`, and it applies and reverts diffs under
        // `scratch_root`. If that overlapped the source root, this function
        // would be editing the user's real tree.
        if paths_overlap(source_root, scratch_root) {
            return Err(ScratchError::InvalidScratchRoot(format!(
                "scratch root must be a directory fully separate from the source root \
                 (source: {}, scratch: {})",
                source_root.display(),
                scratch_root.display()
            )));
        }
        let existing = Self {
            root: scratch_root.to_path_buf(),
        };
        if is_trustworthy_directory(scratch_root)?
            && std::fs::read_to_string(existing.identity_path())
                .ok()
                .as_deref()
                == Some(identity)
        {
            // An interrupted previous run may have left a mutant applied.
            // If recovery itself fails -- a genuine crash mid-diff can leave
            // a patch that no longer reverses cleanly -- don't propagate
            // that as a permanent dead end: every subsequent `mutate` on
            // this workspace would hit the same error until an unrelated
            // source edit happened to change the identity. Fall back to a
            // fresh copy instead, exactly what an outright stale identity
            // already does below.
            if existing.recover_if_dirty().is_ok() {
                return Ok(existing);
            }
        }
        let prepared = Self::prepare(source_root, scratch_root)?;
        std::fs::write(prepared.identity_path(), identity)?;
        Ok(prepared)
    }

    fn marker_path(&self) -> PathBuf {
        self.root.join(".testsweeper-mutate-applied")
    }

    fn identity_path(&self) -> PathBuf {
        self.root.join(".testsweeper-mutate-source")
    }

    pub fn apply(&self, diff: &str) -> Result<(), ScratchError> {
        let sanitized = sanitize_diff_header(diff)?;
        let patch = diffy::Patch::from_str(&sanitized)
            .map_err(|error| ScratchError::ApplyFailed(error.to_string()))?;
        let target = patch_target_path(diff)?;
        let file_path =
            resolve_within_root(&self.root, &target).map_err(ScratchError::ApplyFailed)?;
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
        let target = patch_target_path(diff)?;
        let file_path =
            resolve_within_root(&self.root, &target).map_err(ScratchError::RevertFailed)?;
        let current = std::fs::read_to_string(&file_path)?;
        match diffy::apply(&current, &patch.reverse()) {
            Ok(original) => std::fs::write(&file_path, original)?,
            Err(reverse_error) => {
                // A crash between apply()'s marker-write and file-write, or
                // between revert()'s own file-write and marker-delete, can
                // leave the marker pointing at a diff whose target file is
                // already at its original (pre-mutation) content. Reversing
                // an already-reverted diff fails the hunk-context check
                // above; before treating that as a real error, check
                // whether *forward*-applying the same patch against the
                // current content would succeed -- if it would, the file is
                // already original (that's the state a forward apply
                // expects to start from), so recovering here is a no-op,
                // not a failure.
                if diffy::apply(&current, &patch).is_err() {
                    return Err(ScratchError::RevertFailed(reverse_error.to_string()));
                }
            }
        }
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

/// Resolves `relative` against `root`, rejecting anything that could escape
/// `root`. `PathBuf::join` silently *replaces* the base with an absolute
/// joined path (`root.join("/etc/passwd") == "/etc/passwd"`), and a
/// relative path with `..` components can walk back out of `root` even
/// though it's nominally relative -- either would let `apply`/`revert`
/// write outside the scratch copy, into the real source tree, if a diff's
/// `--- ` header ever claimed such a path. This is the safety boundary
/// that keeps that from being possible, regardless of what the diff says.
fn resolve_within_root(root: &Path, relative: &Path) -> Result<PathBuf, String> {
    if relative.is_absolute() {
        return Err(format!(
            "diff target path must be relative to the scratch root, got an absolute path: {}",
            relative.display()
        ));
    }
    if relative
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return Err(format!(
            "diff target path must not contain '..' components: {}",
            relative.display()
        ));
    }
    Ok(root.join(relative))
}

/// True if `source_root` and `scratch_root` are the same directory, or one
/// is nested inside the other, after resolving symlinks. `prepare` copies
/// from `source_root` and `remove_dir_all`s `scratch_root` before copying
/// into it -- if the two overlapped, that `remove_dir_all` (or the copy
/// itself) could destroy or corrupt the user's real source tree, which is
/// the one thing this whole module exists to prevent. A purely lexical
/// comparison would miss the case where `source_root` (or an ancestor of
/// it) is a symlink pointing at the same directory `scratch_root` names
/// directly, so both paths are resolved via `canonicalize_best_effort`
/// before comparing.
fn paths_overlap(source_root: &Path, scratch_root: &Path) -> bool {
    let source_resolved = canonicalize_best_effort(source_root);
    let scratch_resolved = canonicalize_best_effort(scratch_root);
    source_resolved == scratch_resolved
        || scratch_resolved.starts_with(&source_resolved)
        || source_resolved.starts_with(&scratch_resolved)
}

/// Resolves symlinks/`..` for comparison purposes even when `path` (or a
/// suffix of it) doesn't exist yet -- `scratch_root` is typically created by
/// `prepare` itself, so it can't be `fs::canonicalize`d directly. Walks up
/// to the nearest existing ancestor, canonicalizes that, and re-appends the
/// non-existent suffix (which by definition can't itself be a symlink).
/// Falls back to the original path unresolved if no ancestor exists.
fn canonicalize_best_effort(path: &Path) -> PathBuf {
    let mut suffix = PathBuf::new();
    let mut probe = path;
    loop {
        if let Ok(resolved) = probe.canonicalize() {
            return resolved.join(suffix);
        }
        match (probe.parent(), probe.file_name()) {
            (Some(parent), Some(name)) => {
                suffix = Path::new(name).join(suffix);
                probe = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Restricts `path` (already created) to owner-only access. `scratch_root`
/// lives under a shared, often world-writable temp directory at a
/// predictable name -- another local user must not be able to read, write,
/// or traverse into it once this process owns it.
#[cfg(unix)]
fn restrict_to_owner(path: &Path) -> Result<(), ScratchError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_to_owner(_path: &Path) -> Result<(), ScratchError> {
    Ok(())
}

/// True if an existing `path` is safe to reuse as-is: a real directory (not
/// a symlink another local user could have planted to redirect the copy or
/// its later `cargo build` somewhere attacker-controlled) with permissions
/// restricted to this process's owner, exactly as `prepare` leaves it. A
/// predictable path under a shared temp directory is otherwise
/// unauthenticated -- anything not meeting this bar is treated the same as
/// a stale copy: discarded and re-copied, never trusted.
fn is_trustworthy_directory(path: &Path) -> Result<bool, ScratchError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Ok(false);
    }
    Ok(has_owner_only_permissions(&metadata))
}

#[cfg(unix)]
fn has_owner_only_permissions(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o777 == 0o700
}

#[cfg(not(unix))]
fn has_owner_only_permissions(_metadata: &std::fs::Metadata) -> bool {
    true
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

/// Copies files and directories (only) from `source` into `dest`. Symlinks
/// are intentionally skipped -- neither `is_dir()` nor `is_file()` matches
/// them -- since this is a disposable build/test scratch copy, not a
/// faithful clone of the workspace.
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
    fn prepare_or_reuse_keeps_an_existing_copy_and_recovers_a_leftover_mutation() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        std::fs::create_dir_all(source.path().join("src")).unwrap();
        let original = "pub fn x() -> bool { true }\n";
        std::fs::write(source.path().join("src/lib.rs"), original).unwrap();
        let scratch_parent = tempfile::tempdir().unwrap();
        let scratch_root = scratch_parent.path().join("scratch");
        let first =
            ScratchWorkspace::prepare_or_reuse(source.path(), &scratch_root, "campaign-a").unwrap();
        // Stand in for the scratch copy's build cache, and for a run that was
        // interrupted with a mutant still applied.
        std::fs::create_dir_all(first.root.join("target/debug")).unwrap();
        std::fs::write(first.root.join("target/debug/cached"), "warm").unwrap();
        let diff = "--- src/lib.rs\n+++ src/lib.rs\n@@ -1 +1 @@\n-pub fn x() -> bool { true }\n+pub fn x() -> bool { false }\n";
        first.apply(diff).unwrap();

        let reused =
            ScratchWorkspace::prepare_or_reuse(source.path(), &scratch_root, "campaign-a").unwrap();

        assert!(
            reused.root.join("target/debug/cached").is_file(),
            "an existing copy for the same sources must be reused, keeping its build cache warm"
        );
        assert_eq!(
            std::fs::read_to_string(reused.root.join("src/lib.rs")).unwrap(),
            original,
            "a mutant left applied by an interrupted run must be reverted on reuse"
        );
        assert!(!reused.root.join(".testsweeper-mutate-applied").exists());
    }

    #[test]
    fn prepare_or_reuse_falls_back_to_a_fresh_copy_when_recovery_itself_fails() {
        // A genuine crash mid-diff (not just an ordinary interrupted run)
        // can leave the marker pointing at a diff that no longer reverses
        // cleanly against whatever ended up on disk. Without a fallback,
        // every subsequent `mutate` on this workspace would hit the same
        // recovery error forever, since the identity never changes on its
        // own. Falling back to a fresh copy (exactly what a stale identity
        // already triggers) turns a permanent dead end into a one-time cost.
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        std::fs::create_dir_all(source.path().join("src")).unwrap();
        let original = "pub fn x() -> bool { true }\n";
        std::fs::write(source.path().join("src/lib.rs"), original).unwrap();
        let scratch_parent = tempfile::tempdir().unwrap();
        let scratch_root = scratch_parent.path().join("scratch");
        let first =
            ScratchWorkspace::prepare_or_reuse(source.path(), &scratch_root, "campaign-a").unwrap();
        let diff = "--- src/lib.rs\n+++ src/lib.rs\n@@ -1 +1 @@\n-pub fn x() -> bool { true }\n+pub fn x() -> bool { false }\n";
        first.apply(diff).unwrap();
        // Corrupt the file so the leftover diff matches neither its forward
        // nor reverse pre-image -- both of revert()'s fallback paths fail,
        // simulating a crash that left the scratch in a genuinely
        // unrevertable state.
        std::fs::write(
            scratch_root.join("src/lib.rs"),
            "pub fn x() -> bool { neither_original_nor_mutated() }\n",
        )
        .unwrap();

        let recovered =
            ScratchWorkspace::prepare_or_reuse(source.path(), &scratch_root, "campaign-a").unwrap();

        assert_eq!(
            std::fs::read_to_string(recovered.root.join("src/lib.rs")).unwrap(),
            original,
            "an unrevertable scratch must be wiped and re-copied, not left corrupted"
        );
        assert!(!recovered.root.join(".testsweeper-mutate-applied").exists());
    }

    #[test]
    fn prepare_or_reuse_recopies_when_the_recorded_identity_differs() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        std::fs::create_dir_all(source.path().join("src")).unwrap();
        std::fs::write(source.path().join("src/lib.rs"), "pub fn x() {}\n").unwrap();
        let scratch_parent = tempfile::tempdir().unwrap();
        let scratch_root = scratch_parent.path().join("scratch");
        let first =
            ScratchWorkspace::prepare_or_reuse(source.path(), &scratch_root, "campaign-a").unwrap();
        std::fs::write(first.root.join("stale"), "from the old sources").unwrap();

        // A different campaign fingerprint means different sources, so the
        // stored mutants' diffs would not apply to the old copy.
        let refreshed =
            ScratchWorkspace::prepare_or_reuse(source.path(), &scratch_root, "campaign-b").unwrap();

        assert!(!refreshed.root.join("stale").exists());
        assert!(refreshed.root.join("src/lib.rs").is_file());
    }

    #[test]
    fn prepare_creates_the_scratch_root_with_owner_only_permissions() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        let scratch_parent = tempfile::tempdir().unwrap();
        let scratch_root = scratch_parent.path().join("scratch");

        let scratch = ScratchWorkspace::prepare(source.path(), &scratch_root).unwrap();

        assert!(has_owner_only_permissions(
            &std::fs::metadata(&scratch.root).unwrap()
        ));
    }

    #[test]
    #[cfg(unix)]
    fn prepare_or_reuse_discards_an_existing_directory_with_group_or_other_access() {
        // scratch_root's name is a predictable hash of the workspace path
        // under a shared temp directory (see mutate_scratch_root); another
        // local user could pre-create it -- with a forged identity file --
        // before this process's first mutate run. Even if the forged
        // identity happens to match, permissions that aren't exactly
        // owner-only must never be trusted.
        use std::os::unix::fs::PermissionsExt;

        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        std::fs::create_dir_all(source.path().join("src")).unwrap();
        std::fs::write(source.path().join("src/lib.rs"), "pub fn x() {}\n").unwrap();
        let scratch_parent = tempfile::tempdir().unwrap();
        let scratch_root = scratch_parent.path().join("scratch");

        // Simulate a planted directory: correct identity file, but
        // world-writable.
        std::fs::create_dir_all(&scratch_root).unwrap();
        std::fs::write(
            scratch_root.join(".testsweeper-mutate-source"),
            "planted-identity",
        )
        .unwrap();
        std::fs::write(scratch_root.join("planted"), "attacker-controlled").unwrap();
        std::fs::set_permissions(&scratch_root, std::fs::Permissions::from_mode(0o777)).unwrap();

        let result =
            ScratchWorkspace::prepare_or_reuse(source.path(), &scratch_root, "planted-identity")
                .unwrap();

        assert!(
            !result.root.join("planted").exists(),
            "a directory with unsafe permissions must never be reused, even with a matching identity"
        );
        assert!(result.root.join("src/lib.rs").is_file());
        assert!(has_owner_only_permissions(
            &std::fs::metadata(&result.root).unwrap()
        ));
    }

    #[test]
    #[cfg(unix)]
    fn prepare_or_reuse_discards_an_existing_symlink_at_the_scratch_root() {
        use std::os::unix::fs::symlink;

        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        std::fs::create_dir_all(source.path().join("src")).unwrap();
        std::fs::write(source.path().join("src/lib.rs"), "pub fn x() {}\n").unwrap();
        let scratch_parent = tempfile::tempdir().unwrap();
        let scratch_root = scratch_parent.path().join("scratch");

        // A symlink at the predictable scratch path, pointing somewhere the
        // attacker controls.
        let elsewhere = tempfile::tempdir().unwrap();
        symlink(elsewhere.path(), &scratch_root).unwrap();

        let result =
            ScratchWorkspace::prepare_or_reuse(source.path(), &scratch_root, "any-identity")
                .unwrap();

        assert!(
            !std::fs::symlink_metadata(&result.root)
                .unwrap()
                .file_type()
                .is_symlink(),
            "prepare must replace a symlinked scratch root with a real, owned directory"
        );
        assert!(result.root.join("src/lib.rs").is_file());
    }

    #[test]
    fn prepare_or_reuse_rejects_a_scratch_root_overlapping_the_source_root() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();

        let error = ScratchWorkspace::prepare_or_reuse(
            source.path(),
            &source.path().join("nested-scratch"),
            "campaign-a",
        )
        .unwrap_err();

        assert!(
            matches!(error, ScratchError::InvalidScratchRoot(_)),
            "the reuse path must apply the same overlap guard as prepare, got {error:?}"
        );
        assert!(source.path().join("Cargo.toml").is_file());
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

    #[test]
    fn recover_if_dirty_is_idempotent_when_the_file_was_already_reverted_before_the_crash() {
        // Simulates a crash between revert()'s file-write and marker-delete:
        // the file is already back to original, but the marker was never
        // cleared. A resumed run's recover_if_dirty must not error trying
        // to reverse-apply an already-reverted diff.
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

        // Manually reproduce the crash window: write the marker (as apply()
        // would) but leave the file at its original content, as if apply()
        // crashed before its own file-write, or as if a prior revert()
        // crashed after restoring the file but before clearing the marker.
        std::fs::write(scratch.root.join(".testsweeper-mutate-applied"), diff).unwrap();

        let resumed = ScratchWorkspace {
            root: scratch.root.clone(),
        };
        resumed.recover_if_dirty().unwrap();

        let recovered = std::fs::read_to_string(scratch.root.join("src/lib.rs")).unwrap();
        assert_eq!(recovered, original);
        assert!(!scratch.root.join(".testsweeper-mutate-applied").exists());
    }

    #[test]
    fn revert_is_idempotent_when_called_twice_on_the_same_applied_diff() {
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
        scratch.revert(diff).unwrap();
        // A second revert on an already-reverted file must not error.
        scratch.revert(diff).unwrap();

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

    #[test]
    fn prepare_rejects_a_scratch_root_that_is_the_same_as_the_source_root() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();

        let error = ScratchWorkspace::prepare(source.path(), source.path()).unwrap_err();
        assert!(matches!(error, ScratchError::InvalidScratchRoot(_)));

        // The "source" must be completely untouched: prepare must bail out
        // before doing anything destructive (like `remove_dir_all`).
        assert!(source.path().join("Cargo.toml").is_file());
    }

    #[test]
    fn prepare_rejects_a_scratch_root_nested_inside_the_source_root() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();

        let nested_scratch = source.path().join("nested-scratch");
        let error = ScratchWorkspace::prepare(source.path(), &nested_scratch).unwrap_err();
        assert!(matches!(error, ScratchError::InvalidScratchRoot(_)));
        assert!(!nested_scratch.exists());
    }

    #[test]
    fn prepare_rejects_a_source_root_nested_inside_the_scratch_root() {
        let scratch_parent = tempfile::tempdir().unwrap();
        let nested_source = scratch_parent.path().join("nested-source");
        std::fs::create_dir_all(&nested_source).unwrap();
        std::fs::write(nested_source.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();

        let error = ScratchWorkspace::prepare(&nested_source, scratch_parent.path()).unwrap_err();
        assert!(matches!(error, ScratchError::InvalidScratchRoot(_)));
        // The "source" (an ancestor's-eye-view: scratch_parent contains it)
        // must survive -- prepare must not have called remove_dir_all on
        // scratch_parent, which would have deleted nested_source too.
        assert!(nested_source.join("Cargo.toml").is_file());
    }

    #[test]
    fn prepare_rejects_a_scratch_root_that_is_a_symlink_alias_of_the_source_root() {
        use std::os::unix::fs::symlink;

        let real_source = tempfile::tempdir().unwrap();
        std::fs::write(
            real_source.path().join("Cargo.toml"),
            "[package]\nname=\"x\"\n",
        )
        .unwrap();

        // A symlink pointing at the real source directory: lexically
        // unrelated to real_source.path(), but the same directory once
        // resolved.
        let alias_parent = tempfile::tempdir().unwrap();
        let source_alias = alias_parent.path().join("source-alias");
        symlink(real_source.path(), &source_alias).unwrap();

        // scratch_root == the real (non-symlinked) source path -- a naive
        // lexical comparison against source_alias would see no overlap.
        let error = ScratchWorkspace::prepare(&source_alias, real_source.path()).unwrap_err();
        assert!(matches!(error, ScratchError::InvalidScratchRoot(_)));
        // The real source directory must survive -- prepare must not have
        // called remove_dir_all on it via the alias.
        assert!(real_source.path().join("Cargo.toml").is_file());
    }

    #[test]
    fn apply_rejects_a_diff_targeting_an_absolute_path_outside_the_scratch_root() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        std::fs::create_dir_all(source.path().join("src")).unwrap();
        std::fs::write(source.path().join("src/lib.rs"), "pub fn x() {}\n").unwrap();

        // A canary file outside the scratch root that a path-traversal bug
        // could otherwise overwrite.
        let canary_dir = tempfile::tempdir().unwrap();
        let canary = canary_dir.path().join("canary.txt");
        std::fs::write(&canary, "untouched\n").unwrap();

        let scratch_parent = tempfile::tempdir().unwrap();
        let scratch =
            ScratchWorkspace::prepare(source.path(), &scratch_parent.path().join("scratch"))
                .unwrap();

        let malicious_diff = format!(
            "--- {}\n+++ {}\n@@ -1 +1 @@\n-untouched\n+pwned\n",
            canary.display(),
            canary.display()
        );

        let error = scratch.apply(&malicious_diff).unwrap_err();
        assert!(matches!(error, ScratchError::ApplyFailed(_)));
        assert_eq!(std::fs::read_to_string(&canary).unwrap(), "untouched\n");
    }

    #[test]
    fn apply_rejects_a_diff_targeting_a_path_with_parent_dir_components() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        std::fs::create_dir_all(source.path().join("src")).unwrap();
        std::fs::write(source.path().join("src/lib.rs"), "pub fn x() {}\n").unwrap();

        let scratch_parent = tempfile::tempdir().unwrap();
        // A sibling file next to the scratch root that "../escape.txt"
        // would resolve to, if the traversal weren't rejected.
        let escape_target = scratch_parent.path().join("escape.txt");
        std::fs::write(&escape_target, "untouched\n").unwrap();

        let scratch =
            ScratchWorkspace::prepare(source.path(), &scratch_parent.path().join("scratch"))
                .unwrap();

        let malicious_diff =
            "--- ../escape.txt\n+++ ../escape.txt\n@@ -1 +1 @@\n-untouched\n+pwned\n";

        let error = scratch.apply(malicious_diff).unwrap_err();
        assert!(matches!(error, ScratchError::ApplyFailed(_)));
        assert_eq!(
            std::fs::read_to_string(&escape_target).unwrap(),
            "untouched\n"
        );
    }

    #[test]
    fn revert_rejects_a_diff_targeting_an_absolute_path_outside_the_scratch_root() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();

        let canary_dir = tempfile::tempdir().unwrap();
        let canary = canary_dir.path().join("canary.txt");
        // Pretend this is already "mutated" content, so that a
        // (guard-less) reverse-apply of the diff below would cleanly
        // succeed in restoring "untouched" -- if the guard didn't stop it
        // first.
        std::fs::write(&canary, "pwned\n").unwrap();

        let scratch_parent = tempfile::tempdir().unwrap();
        let scratch =
            ScratchWorkspace::prepare(source.path(), &scratch_parent.path().join("scratch"))
                .unwrap();

        let malicious_diff = format!(
            "--- {}\n+++ {}\n@@ -1 +1 @@\n-untouched\n+pwned\n",
            canary.display(),
            canary.display()
        );

        let error = scratch.revert(&malicious_diff).unwrap_err();
        assert!(matches!(error, ScratchError::RevertFailed(_)));
        assert_eq!(std::fs::read_to_string(&canary).unwrap(), "pwned\n");
    }
}
