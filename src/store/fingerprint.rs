use cargo_metadata::{Metadata, MetadataCommand, Package, TargetKind};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

use crate::model::CampaignFingerprint;

use super::{EnvironmentKey, StoreError, StoreResult};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FingerprintInput {
    pub files: Vec<PathBuf>,
    pub cargo_args: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub tool_versions: BTreeMap<String, String>,
    pub coverage_options: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FingerprintSet {
    pub campaign: CampaignFingerprint,
    pub semantic: String,
    pub environment: EnvironmentKey,
}

pub fn compute_fingerprints(input: &FingerprintInput) -> StoreResult<FingerprintSet> {
    let files = discover_workspace_files(&input.files)?;
    let environment = derive_environment_key(&input.environment)?;

    let mut semantic = Sha256::new();
    hash_string(&mut semantic, "kind", "testsweeper-semantic-v1");
    for (relative_path, canonical_path) in &files {
        hash_string(&mut semantic, "file_path", relative_path);
        hash_bytes(&mut semantic, "file_bytes", &std::fs::read(canonical_path)?);
    }

    for argument in &input.cargo_args {
        hash_string(&mut semantic, "cargo_arg", argument);
    }

    for key in semantic_environment_keys(&input.environment) {
        if let Some(value) = input.environment.get(key) {
            hash_string(&mut semantic, "environment_key", key);
            hash_string(&mut semantic, "environment_value", value);
        }
    }

    for (key, value) in &input.coverage_options {
        hash_string(&mut semantic, "coverage_key", key);
        hash_string(&mut semantic, "coverage_value", value);
    }

    let semantic = hex::encode(semantic.finalize());

    let mut campaign = Sha256::new();
    hash_string(&mut campaign, "kind", "testsweeper-campaign-v1");
    hash_string(&mut campaign, "semantic", &semantic);
    hash_string(
        &mut campaign,
        "environment",
        &serde_json::to_string(&environment)?,
    );

    for key in campaign_environment_keys(&input.environment) {
        if let Some(value) = input.environment.get(key) {
            hash_string(&mut campaign, "campaign_environment_key", key);
            hash_string(&mut campaign, "campaign_environment_value", value);
        }
    }

    for (key, value) in &input.coverage_options {
        hash_string(&mut campaign, "campaign_coverage_key", key);
        hash_string(&mut campaign, "campaign_coverage_value", value);
    }

    for (key, value) in &input.tool_versions {
        hash_string(&mut campaign, "tool_key", key);
        hash_string(&mut campaign, "tool_value", value);
    }

    Ok(FingerprintSet {
        campaign: CampaignFingerprint(hex::encode(campaign.finalize())),
        semantic,
        environment,
    })
}

fn discover_workspace_files(paths: &[PathBuf]) -> StoreResult<Vec<(String, PathBuf)>> {
    if paths.is_empty() {
        return Err(StoreError::InvalidFingerprintInput(
            "at least one file or directory is required".to_owned(),
        ));
    }

    let canonical_hints = paths
        .iter()
        .map(|path| canonicalize_existing(path))
        .collect::<StoreResult<Vec<_>>>()?;
    let workspace_root = resolve_workspace_root(&canonical_hints)?;
    let workspace_manifest = workspace_root.join("Cargo.toml");
    let metadata = load_metadata(&workspace_manifest)?;

    for hint in &canonical_hints {
        if !hint.starts_with(&workspace_root) {
            return Err(StoreError::PathOutsideWorkspace(hint.display().to_string()));
        }
    }

    let mut files = BTreeMap::new();
    add_workspace_file(&mut files, &workspace_root, &workspace_manifest)?;
    add_optional_workspace_file(
        &mut files,
        &workspace_root,
        &workspace_root.join("Cargo.lock"),
    )?;
    add_optional_workspace_file(
        &mut files,
        &workspace_root,
        &workspace_root.join(".cargo/config"),
    )?;
    add_optional_workspace_file(
        &mut files,
        &workspace_root,
        &workspace_root.join(".cargo/config.toml"),
    )?;
    add_optional_workspace_file(
        &mut files,
        &workspace_root,
        &workspace_root.join(".config/nextest.toml"),
    )?;

    for package in metadata
        .packages
        .iter()
        .filter(|package| metadata.workspace_members.contains(&package.id))
    {
        add_workspace_file(
            &mut files,
            &workspace_root,
            package.manifest_path.as_std_path(),
        )?;

        for source in package_source_files(package)? {
            add_workspace_file(&mut files, &workspace_root, &source)?;
        }
    }

    if files.is_empty() {
        return Err(StoreError::InvalidFingerprintInput(
            "no fingerprintable files were found".to_owned(),
        ));
    }

    Ok(files.into_iter().collect())
}

fn resolve_workspace_root(paths: &[PathBuf]) -> StoreResult<PathBuf> {
    let mut workspace_root = None;

    for path in paths {
        let manifest = find_manifest_for_hint(path)?;
        let metadata = load_metadata(&manifest)?;
        let current_root = canonicalize_existing(metadata.workspace_root.as_std_path())?;

        match &workspace_root {
            Some(existing) if existing != &current_root => {
                return Err(StoreError::InvalidFingerprintInput(
                    "fingerprint paths span multiple workspaces".to_owned(),
                ));
            }
            Some(_) => {}
            None => workspace_root = Some(current_root),
        }
    }

    workspace_root.ok_or_else(|| {
        StoreError::InvalidFingerprintInput(
            "could not determine a Cargo workspace from fingerprint inputs".to_owned(),
        )
    })
}

fn find_manifest_for_hint(path: &Path) -> StoreResult<PathBuf> {
    if path.file_name() == Some(OsStr::new("Cargo.toml")) {
        return Ok(path.to_path_buf());
    }

    let mut current = if path.is_dir() {
        Some(path)
    } else {
        path.parent()
    };

    while let Some(dir) = current {
        let manifest = dir.join("Cargo.toml");
        if manifest.is_file() {
            return Ok(manifest);
        }
        current = dir.parent();
    }

    Err(StoreError::InvalidFingerprintInput(format!(
        "path {} is not inside a Cargo workspace",
        path.display()
    )))
}

fn load_metadata(manifest_path: &Path) -> StoreResult<Metadata> {
    MetadataCommand::new()
        .manifest_path(manifest_path)
        .no_deps()
        .exec()
        .map_err(|error| {
            StoreError::InvalidFingerprintInput(format!(
                "failed to load cargo metadata from {}: {error}",
                manifest_path.display()
            ))
        })
}

fn package_source_files(package: &Package) -> StoreResult<BTreeSet<PathBuf>> {
    let package_root = package
        .manifest_path
        .as_std_path()
        .parent()
        .ok_or_else(|| {
            StoreError::InvalidFingerprintInput(format!(
                "package manifest {} has no parent directory",
                package.manifest_path
            ))
        })
        .and_then(canonicalize_existing)?;

    let mut files = BTreeSet::new();
    let mut walked_roots = BTreeSet::new();

    for target in &package.targets {
        let src_path = canonicalize_existing(target.src_path.as_std_path())?;
        if is_rust_source(&src_path) {
            files.insert(src_path.clone());
        }

        if let Some(source_root) = target_source_root(&package_root, &src_path, &target.kind)?
            && walked_roots.insert(source_root.clone())
        {
            collect_rust_files(&source_root, &mut files)?;
        }
    }

    Ok(files)
}

fn target_source_root(
    package_root: &Path,
    src_path: &Path,
    kinds: &[TargetKind],
) -> StoreResult<Option<PathBuf>> {
    if kinds.contains(&TargetKind::CustomBuild) {
        return Ok(None);
    }

    let Some(parent) = src_path.parent() else {
        return Ok(None);
    };

    let canonical_parent = canonicalize_existing(parent)?;
    if canonical_parent.starts_with(package_root) {
        return Ok(Some(canonical_parent));
    }

    Ok(None)
}

fn collect_rust_files(root: &Path, files: &mut BTreeSet<PathBuf>) -> StoreResult<()> {
    for entry in WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| !is_excluded(entry.path()))
    {
        let entry = entry.map_err(|error| StoreError::Io(io_error(error)))?;
        if entry.file_type().is_file() && is_rust_source(entry.path()) && !is_excluded(entry.path())
        {
            files.insert(canonicalize_existing(entry.path())?);
        }
    }

    Ok(())
}

fn add_optional_workspace_file(
    files: &mut BTreeMap<String, PathBuf>,
    workspace_root: &Path,
    path: &Path,
) -> StoreResult<()> {
    if path.is_file() {
        add_workspace_file(files, workspace_root, path)?;
    }
    Ok(())
}

fn add_workspace_file(
    files: &mut BTreeMap<String, PathBuf>,
    workspace_root: &Path,
    path: &Path,
) -> StoreResult<()> {
    let canonical = canonicalize_existing(path)?;
    let relative = canonical
        .strip_prefix(workspace_root)
        .map_err(|_| StoreError::PathOutsideWorkspace(canonical.display().to_string()))?;
    let normalized = normalize_relative_path(relative)?;
    files.entry(normalized).or_insert(canonical);
    Ok(())
}

fn canonicalize_existing(path: &Path) -> StoreResult<PathBuf> {
    std::fs::canonicalize(path).map_err(StoreError::from)
}

fn normalize_relative_path(path: &Path) -> StoreResult<String> {
    let text = path
        .iter()
        .map(|component| {
            component.to_str().ok_or_else(|| {
                StoreError::InvalidFingerprintInput(format!(
                    "path {} is not valid UTF-8",
                    path.display()
                ))
            })
        })
        .collect::<Result<Vec<_>, _>>()?
        .join("/");

    if text.is_empty() {
        return Err(StoreError::MissingFileName(path.display().to_string()));
    }

    Ok(text)
}

fn semantic_environment_keys(environment: &BTreeMap<String, String>) -> BTreeSet<&str> {
    environment
        .keys()
        .filter_map(|key| match key.as_str() {
            "RUSTFLAGS" | "RUSTDOCFLAGS" | "NEXTEST_PROFILE" => Some(key.as_str()),
            key if is_target_runner_key(key) => Some(key),
            _ => None,
        })
        .collect()
}

fn campaign_environment_keys(environment: &BTreeMap<String, String>) -> BTreeSet<&str> {
    environment
        .keys()
        .filter_map(|key| match key.as_str() {
            "RUSTFLAGS" | "RUSTDOCFLAGS" | "CARGO_BUILD_TARGET" | "CARGO_TARGET_DIR"
            | "CARGO_PROFILE" | "NEXTEST_PROFILE" => Some(key.as_str()),
            key if is_target_runner_key(key) => Some(key),
            _ => None,
        })
        .collect()
}

fn derive_environment_key(environment: &BTreeMap<String, String>) -> StoreResult<EnvironmentKey> {
    let os = std::env::consts::OS.to_owned();
    let architecture = std::env::consts::ARCH.to_owned();
    let target_triple = environment
        .get("CARGO_BUILD_TARGET")
        .cloned()
        .unwrap_or_else(|| "host".to_owned());
    let cargo_profile = environment
        .get("CARGO_PROFILE")
        .cloned()
        .unwrap_or_else(|| "debug".to_owned());
    let cpu_count = std::thread::available_parallelism()
        .map(|parallelism| parallelism.get())
        .map_err(|_| StoreError::Clock)?;

    Ok(EnvironmentKey {
        os,
        architecture,
        target_triple,
        cargo_profile,
        cpu_count,
    })
}

fn hash_string(hasher: &mut Sha256, field: &str, value: &str) {
    hash_bytes(hasher, field, value.as_bytes());
}

fn hash_bytes(hasher: &mut Sha256, field: &str, value: &[u8]) {
    let field_bytes = field.as_bytes();
    hasher.update((field_bytes.len() as u64).to_le_bytes());
    hasher.update(field_bytes);
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value);
}

fn is_rust_source(path: &Path) -> bool {
    path.extension() == Some(OsStr::new("rs"))
}

fn is_excluded(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(
            component,
            Component::Normal(name)
                if name == OsStr::new(".git") || name == OsStr::new("target")
        )
    })
}

fn is_target_runner_key(key: &str) -> bool {
    key.starts_with("CARGO_TARGET_") && key.ends_with("_RUNNER")
}

fn io_error(error: walkdir::Error) -> std::io::Error {
    error.io_error().map_or_else(
        || std::io::Error::other(error.to_string()),
        |source| std::io::Error::new(source.kind(), source.to_string()),
    )
}
