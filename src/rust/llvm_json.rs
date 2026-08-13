use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::Deserialize;
use serde_json::Value;

use crate::model::{SignalElementDescriptor, SignalFamily};

use super::source_filter::{ExclusionIndex, SourceFilterError, SourceSpan, build_exclusion_index};

#[derive(Clone, Debug)]
pub struct CoverageFilters {
    workspace_source_root: PathBuf,
    workspace_root: NormalizedPath,
    package_source_roots: Vec<PathBuf>,
    package_roots: Vec<NormalizedPath>,
    include_globs: GlobSet,
    has_include_globs: bool,
    exclude_globs: GlobSet,
}

impl CoverageFilters {
    pub fn new(
        workspace_roots: Vec<PathBuf>,
        include_globs: Vec<String>,
        exclude_globs: Vec<String>,
    ) -> Result<Self, CoverageParseError> {
        let workspace_root = workspace_roots.first().cloned().ok_or_else(|| {
            CoverageParseError::InvalidRoots("at least one workspace root is required".to_owned())
        })?;
        Self::for_workspace(
            workspace_root,
            workspace_roots,
            include_globs,
            exclude_globs,
        )
    }

    pub fn for_workspace(
        workspace_root: PathBuf,
        package_roots: Vec<PathBuf>,
        include_globs: Vec<String>,
        exclude_globs: Vec<String>,
    ) -> Result<Self, CoverageParseError> {
        if package_roots.is_empty() {
            return Err(CoverageParseError::InvalidRoots(
                "at least one package root is required".to_owned(),
            ));
        }
        let mut package_roots = package_roots
            .into_iter()
            .map(|root| (NormalizedPath::from_path(&root), root))
            .collect::<Vec<_>>();
        package_roots.sort_by(|left, right| left.0.cmp(&right.0));
        package_roots.dedup_by(|left, right| left.0 == right.0);
        let (normalized_package_roots, package_source_roots) = package_roots.into_iter().unzip();

        Ok(Self {
            workspace_source_root: workspace_root.clone(),
            workspace_root: NormalizedPath::from_path(&workspace_root),
            package_source_roots,
            package_roots: normalized_package_roots,
            has_include_globs: !include_globs.is_empty(),
            include_globs: build_glob_set("include", include_globs)?,
            exclude_globs: build_glob_set("exclude", exclude_globs)?,
        })
    }

    fn classify_path(&self, raw_path: &str) -> PathDecision {
        let normalized = NormalizedPath::from_str(raw_path);
        let Some((workspace_relative, package_relative)) =
            self.workspace_and_package_relative_paths(&normalized)
        else {
            return PathDecision::Remove(RemovalRule::OutsideWorkspace);
        };

        if is_generated_output_path(&package_relative) {
            return PathDecision::Remove(RemovalRule::GeneratedOutput);
        }

        if is_default_test_path(&package_relative) {
            return PathDecision::Remove(RemovalRule::DefaultTestPath);
        }

        let filter_path = package_relative.to_path_buf();
        if self.has_include_globs && !self.include_globs.is_match(&filter_path) {
            return PathDecision::Remove(RemovalRule::UserInclude);
        }

        if self.exclude_globs.is_match(&filter_path) {
            return PathDecision::Remove(RemovalRule::UserExclude);
        }

        PathDecision::Keep(workspace_relative.to_path_buf())
    }

    fn workspace_and_package_relative_paths(
        &self,
        path: &NormalizedPath,
    ) -> Option<(NormalizedPath, NormalizedPath)> {
        if path.is_absolute_like {
            let workspace_relative = path.strip_prefix(&self.workspace_root)?;
            let package_relative = self
                .package_roots
                .iter()
                .filter_map(|root| path.strip_prefix(root))
                .min_by_key(|relative| relative.components.len())?;
            Some((workspace_relative, package_relative))
        } else if path.components.iter().any(|component| component == "..") {
            None
        } else {
            for (source_root, normalized_root) in
                self.package_source_roots.iter().zip(&self.package_roots)
            {
                if source_root.join(path.to_path_buf()).exists() {
                    let workspace_prefix = normalized_root.strip_prefix(&self.workspace_root)?;
                    return Some((workspace_prefix.join(path), path.clone()));
                }
            }

            let package_relative = self
                .package_roots
                .iter()
                .filter_map(|root| {
                    let workspace_prefix = root.strip_prefix(&self.workspace_root)?;
                    path.strip_prefix(&workspace_prefix)
                })
                .min_by_key(|relative| relative.components.len())?;
            Some((path.clone(), package_relative))
        }
    }

    fn source_path_for(&self, relative_path: &Path) -> PathBuf {
        let candidate = self.workspace_source_root.join(relative_path);
        if candidate.exists() {
            candidate
        } else {
            relative_path.to_path_buf()
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoverageElement {
    pub family: SignalFamily,
    pub path: PathBuf,
    pub span: SourceSpan,
    pub discriminator: u64,
    pub outcome: Option<BranchOutcome>,
}

impl CoverageElement {
    fn canonical_key(&self) -> String {
        let path = path_to_slash_string(&self.path);
        let base = format!(
            "{path}:{}:{}-{}:{}#{}",
            self.span.start_line,
            self.span.start_col,
            self.span.end_line,
            self.span.end_col,
            self.discriminator
        );
        match self.outcome {
            Some(BranchOutcome::True) => format!("{base}=>true"),
            Some(BranchOutcome::False) => format!("{base}=>false"),
            None => base,
        }
    }

    fn display(&self) -> BTreeMap<String, String> {
        let mut display = BTreeMap::from([
            ("path".to_owned(), path_to_slash_string(&self.path)),
            ("start_line".to_owned(), self.span.start_line.to_string()),
            ("start_col".to_owned(), self.span.start_col.to_string()),
            ("end_line".to_owned(), self.span.end_line.to_string()),
            ("end_col".to_owned(), self.span.end_col.to_string()),
            ("discriminator".to_owned(), self.discriminator.to_string()),
        ]);
        if let Some(outcome) = self.outcome {
            display.insert("outcome".to_owned(), outcome.as_str().to_owned());
        }
        display
    }
}

impl Ord for CoverageElement {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (
            self.family,
            &self.path,
            self.span,
            self.discriminator,
            self.outcome,
        )
            .cmp(&(
                other.family,
                &other.path,
                other.span,
                other.discriminator,
                other.outcome,
            ))
    }
}

impl PartialOrd for CoverageElement {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum BranchOutcome {
    True,
    False,
}

impl BranchOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::True => "true",
            Self::False => "false",
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct NormalizedCoverage {
    pub elements: Vec<CoverageElement>,
    pub removal_counts: BTreeMap<RemovalRule, usize>,
}

impl NormalizedCoverage {
    pub fn into_descriptors(self) -> Vec<SignalElementDescriptor> {
        self.elements
            .into_iter()
            .map(|element| SignalElementDescriptor {
                family: element.family,
                canonical_key: element.canonical_key(),
                display: element.display(),
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum RemovalRule {
    OutsideWorkspace,
    DefaultTestPath,
    GeneratedOutput,
    UserInclude,
    UserExclude,
    StructuralTestCode,
    ZeroCount,
}

impl RemovalRule {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OutsideWorkspace => "outside_workspace",
            Self::DefaultTestPath => "default_test_path",
            Self::GeneratedOutput => "generated_output",
            Self::UserInclude => "user_include",
            Self::UserExclude => "user_exclude",
            Self::StructuralTestCode => "structural_test_code",
            Self::ZeroCount => "zero_count",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CoverageParseError {
    #[error("invalid coverage roots: {0}")]
    InvalidRoots(String),
    #[error("failed to parse LLVM coverage JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid {glob_type} glob `{pattern}`: {source}")]
    InvalidGlob {
        glob_type: &'static str,
        pattern: String,
        #[source]
        source: globset::Error,
    },
    #[error("region entry in function `{function}` must contain 8 numeric fields, got {actual}")]
    InvalidRegion { function: String, actual: usize },
    #[error("branch entry in function `{function}` must contain 9 numeric fields, got {actual}")]
    InvalidBranch { function: String, actual: usize },
    #[error("{kind} entry in function `{function}` has non-integer field at index {index}")]
    NonIntegerField {
        kind: &'static str,
        function: String,
        index: usize,
    },
    #[error("{kind} entry in function `{function}` refers to missing filename index {index}")]
    MissingFilename {
        kind: &'static str,
        function: String,
        index: usize,
    },
    #[error("failed to build source exclusion index for {path}: {source}")]
    SourceFilter {
        path: String,
        #[source]
        source: SourceFilterError,
    },
}

pub fn parse_llvm_export(
    bytes: &[u8],
    filters: &CoverageFilters,
    families: &[SignalFamily],
) -> Result<NormalizedCoverage, CoverageParseError> {
    let export: LlvmExport = serde_json::from_slice(bytes)?;
    let active_families = families.iter().copied().collect::<BTreeSet<_>>();
    let mut elements = Vec::new();
    let mut removal_counts = BTreeMap::new();
    let mut source_indexes = BTreeMap::<PathBuf, ExclusionIndex>::new();

    for data in export.data {
        for function in data.functions {
            if active_families.contains(&SignalFamily::Regions) {
                collect_regions(
                    &function,
                    filters,
                    &mut source_indexes,
                    &mut removal_counts,
                    &mut elements,
                )?;
            }
            if active_families.contains(&SignalFamily::Branches) {
                collect_branches(
                    &function,
                    filters,
                    &mut source_indexes,
                    &mut removal_counts,
                    &mut elements,
                )?;
            }
        }
    }

    elements.sort();
    elements.dedup();
    Ok(NormalizedCoverage {
        elements,
        removal_counts,
    })
}

fn collect_regions(
    function: &LlvmFunction,
    filters: &CoverageFilters,
    source_indexes: &mut BTreeMap<PathBuf, ExclusionIndex>,
    removal_counts: &mut BTreeMap<RemovalRule, usize>,
    elements: &mut Vec<CoverageElement>,
) -> Result<(), CoverageParseError> {
    for raw_region in &function.regions {
        let region = RegionRecord::try_from_value(raw_region, &function.name)?;
        if region.count == 0 {
            increment(removal_counts, RemovalRule::ZeroCount);
            continue;
        }

        let Some(path) = filename_for(
            &function.filenames,
            region.file_id,
            "region",
            &function.name,
            filters,
            removal_counts,
        )?
        else {
            continue;
        };
        let span = SourceSpan::new(
            region.start_line,
            region.start_col,
            region.end_line,
            region.end_col,
        );
        if is_span_excluded(filters, &path, span, source_indexes)? {
            increment(removal_counts, RemovalRule::StructuralTestCode);
            continue;
        }

        elements.push(CoverageElement {
            family: SignalFamily::Regions,
            path,
            span,
            discriminator: region.discriminator,
            outcome: None,
        });
    }
    Ok(())
}

fn collect_branches(
    function: &LlvmFunction,
    filters: &CoverageFilters,
    source_indexes: &mut BTreeMap<PathBuf, ExclusionIndex>,
    removal_counts: &mut BTreeMap<RemovalRule, usize>,
    elements: &mut Vec<CoverageElement>,
) -> Result<(), CoverageParseError> {
    for raw_branch in &function.branches {
        let branch = BranchRecord::try_from_value(raw_branch, &function.name)?;
        let Some(path) = filename_for(
            &function.filenames,
            branch.file_id,
            "branch",
            &function.name,
            filters,
            removal_counts,
        )?
        else {
            continue;
        };
        let span = SourceSpan::new(
            branch.start_line,
            branch.start_col,
            branch.end_line,
            branch.end_col,
        );
        if is_span_excluded(filters, &path, span, source_indexes)? {
            increment(removal_counts, RemovalRule::StructuralTestCode);
            continue;
        }

        if branch.true_count > 0 {
            elements.push(CoverageElement {
                family: SignalFamily::Branches,
                path: path.clone(),
                span,
                discriminator: branch.discriminator,
                outcome: Some(BranchOutcome::True),
            });
        } else {
            increment(removal_counts, RemovalRule::ZeroCount);
        }

        if branch.false_count > 0 {
            elements.push(CoverageElement {
                family: SignalFamily::Branches,
                path,
                span,
                discriminator: branch.discriminator,
                outcome: Some(BranchOutcome::False),
            });
        } else {
            increment(removal_counts, RemovalRule::ZeroCount);
        }
    }
    Ok(())
}

fn filename_for(
    filenames: &[String],
    file_id: u64,
    kind: &'static str,
    function: &str,
    filters: &CoverageFilters,
    removal_counts: &mut BTreeMap<RemovalRule, usize>,
) -> Result<Option<PathBuf>, CoverageParseError> {
    let index = usize::try_from(file_id).map_err(|_| CoverageParseError::MissingFilename {
        kind,
        function: function.to_owned(),
        index: usize::MAX,
    })?;
    let Some(filename) = filenames.get(index) else {
        return Err(CoverageParseError::MissingFilename {
            kind,
            function: function.to_owned(),
            index,
        });
    };
    Ok(resolve_coverage_path(filters, filename, removal_counts))
}

fn is_span_excluded(
    filters: &CoverageFilters,
    relative_path: &Path,
    span: SourceSpan,
    source_indexes: &mut BTreeMap<PathBuf, ExclusionIndex>,
) -> Result<bool, CoverageParseError> {
    if !relative_path
        .extension()
        .is_some_and(|extension| extension == "rs")
    {
        return Ok(false);
    }

    let index = if let Some(index) = source_indexes.get(relative_path) {
        index
    } else {
        let source_path = filters.source_path_for(relative_path);
        let source_index = match fs::read_to_string(&source_path) {
            Ok(source) => build_exclusion_index(&source_path, &source).map_err(|source| {
                CoverageParseError::SourceFilter {
                    path: source_path.display().to_string(),
                    source,
                }
            })?,
            Err(_) => ExclusionIndex::default(),
        };
        source_indexes.insert(relative_path.to_path_buf(), source_index);
        source_indexes
            .get(relative_path)
            .expect("source index was inserted immediately before lookup")
    };

    Ok(index.overlaps(span) || index.contains(span))
}

#[derive(Clone, Copy, Debug)]
struct RegionRecord {
    start_line: u32,
    start_col: u32,
    end_line: u32,
    end_col: u32,
    count: u64,
    file_id: u64,
    discriminator: u64,
}

impl RegionRecord {
    fn try_from_value(value: &Value, function: &str) -> Result<Self, CoverageParseError> {
        let fields = numeric_fields(value, "region", function, 8)?;
        Ok(Self {
            start_line: to_u32_field(fields[0]),
            start_col: to_u32_field(fields[1]),
            end_line: to_u32_field(fields[2]),
            end_col: to_u32_field(fields[3]),
            count: fields[4],
            file_id: fields[5],
            discriminator: fields[7],
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct BranchRecord {
    start_line: u32,
    start_col: u32,
    end_line: u32,
    end_col: u32,
    true_count: u64,
    false_count: u64,
    file_id: u64,
    discriminator: u64,
}

impl BranchRecord {
    fn try_from_value(value: &Value, function: &str) -> Result<Self, CoverageParseError> {
        let fields = numeric_fields(value, "branch", function, 9)?;
        Ok(Self {
            start_line: to_u32_field(fields[0]),
            start_col: to_u32_field(fields[1]),
            end_line: to_u32_field(fields[2]),
            end_col: to_u32_field(fields[3]),
            true_count: fields[4],
            false_count: fields[5],
            file_id: fields[6],
            discriminator: fields[8],
        })
    }
}

fn numeric_fields(
    value: &Value,
    kind: &'static str,
    function: &str,
    expected_len: usize,
) -> Result<Vec<u64>, CoverageParseError> {
    let Some(array) = value.as_array() else {
        return match kind {
            "region" => Err(CoverageParseError::InvalidRegion {
                function: function.to_owned(),
                actual: 0,
            }),
            "branch" => Err(CoverageParseError::InvalidBranch {
                function: function.to_owned(),
                actual: 0,
            }),
            _ => unreachable!("unsupported LLVM coverage record kind"),
        };
    };

    if array.len() != expected_len {
        return match kind {
            "region" => Err(CoverageParseError::InvalidRegion {
                function: function.to_owned(),
                actual: array.len(),
            }),
            "branch" => Err(CoverageParseError::InvalidBranch {
                function: function.to_owned(),
                actual: array.len(),
            }),
            _ => unreachable!("unsupported LLVM coverage record kind"),
        };
    }

    array
        .iter()
        .enumerate()
        .map(|(index, field)| {
            field
                .as_u64()
                .ok_or_else(|| CoverageParseError::NonIntegerField {
                    kind,
                    function: function.to_owned(),
                    index,
                })
        })
        .collect()
}

#[derive(Debug, Deserialize)]
struct LlvmExport {
    data: Vec<LlvmData>,
}

#[derive(Debug, Deserialize)]
struct LlvmData {
    #[serde(default)]
    functions: Vec<LlvmFunction>,
}

#[derive(Debug, Deserialize)]
struct LlvmFunction {
    name: String,
    #[serde(default)]
    regions: Vec<Value>,
    #[serde(default)]
    branches: Vec<Value>,
    #[serde(default)]
    filenames: Vec<String>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct NormalizedPath {
    components: Vec<String>,
    is_absolute_like: bool,
}

impl NormalizedPath {
    fn from_path(path: &Path) -> Self {
        Self::from_str(&path_to_slash_string(path))
    }

    fn from_str(path: &str) -> Self {
        let slash_path = path.replace('\\', "/");
        let is_absolute_like = slash_path.starts_with('/')
            || slash_path
                .as_bytes()
                .get(1)
                .is_some_and(|byte| *byte == b':');
        let components = slash_path
            .split('/')
            .filter(|component| !component.is_empty() && *component != ".")
            .map(ToOwned::to_owned)
            .collect();
        Self {
            components,
            is_absolute_like,
        }
    }

    fn strip_prefix(&self, prefix: &Self) -> Option<Self> {
        if !self.components.starts_with(&prefix.components) {
            return None;
        }
        Some(Self {
            components: self.components[prefix.components.len()..].to_vec(),
            is_absolute_like: false,
        })
    }

    fn join(&self, suffix: &Self) -> Self {
        let mut components = self.components.clone();
        components.extend(suffix.components.iter().cloned());
        Self {
            components,
            is_absolute_like: self.is_absolute_like,
        }
    }

    fn to_path_buf(&self) -> PathBuf {
        self.components.iter().collect()
    }
}

enum PathDecision {
    Keep(PathBuf),
    Remove(RemovalRule),
}

fn resolve_coverage_path(
    filters: &CoverageFilters,
    raw_path: &str,
    removal_counts: &mut BTreeMap<RemovalRule, usize>,
) -> Option<PathBuf> {
    match filters.classify_path(raw_path) {
        PathDecision::Keep(path) => Some(path),
        PathDecision::Remove(rule) => {
            increment(removal_counts, rule);
            None
        }
    }
}

fn is_default_test_path(path: &NormalizedPath) -> bool {
    let Some(file_name) = path.components.last() else {
        return false;
    };

    path.components
        .first()
        .is_some_and(|component| matches!(component.as_str(), "tests" | "benches" | "examples"))
        || file_name == "tests.rs"
        || file_name.ends_with("_tests.rs")
        || file_name.ends_with("-tests.rs")
}

fn is_generated_output_path(path: &NormalizedPath) -> bool {
    path.components
        .first()
        .is_some_and(|component| component == "target")
}

fn build_glob_set(
    glob_type: &'static str,
    patterns: Vec<String>,
) -> Result<GlobSet, CoverageParseError> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = Glob::new(&pattern).map_err(|source| CoverageParseError::InvalidGlob {
            glob_type,
            pattern,
            source,
        })?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|source| CoverageParseError::InvalidGlob {
            glob_type,
            pattern: "<glob-set>".to_owned(),
            source,
        })
}

fn increment(counts: &mut BTreeMap<RemovalRule, usize>, rule: RemovalRule) {
    *counts.entry(rule).or_default() += 1;
}

fn path_to_slash_string(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(value) => Some(value.to_string_lossy().into_owned()),
            Component::Prefix(prefix) => Some(prefix.as_os_str().to_string_lossy().into_owned()),
            Component::RootDir | Component::CurDir => None,
            Component::ParentDir => Some("..".to_owned()),
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn to_u32_field(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use crate::model::SignalFamily;

    use super::{CoverageFilters, CoverageParseError, parse_llvm_export};

    #[test]
    fn covered_regions_receive_stable_campaign_local_keys() {
        let coverage = parse_llvm_export(
            include_bytes!("../../tests/fixtures/llvm-regions.json"),
            &filters(),
            &[SignalFamily::Regions],
        )
        .unwrap();

        assert_eq!(coverage.elements.len(), 2);
        assert!(
            coverage
                .elements
                .iter()
                .all(|element| element.path.is_relative())
        );

        let keys = coverage
            .into_descriptors()
            .into_iter()
            .map(|descriptor| descriptor.canonical_key)
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            vec![
                "src/lib.rs:1:1-12:1#0".to_owned(),
                "src/lib.rs:15:1-20:1#0".to_owned(),
            ]
        );
    }

    #[test]
    fn covered_branches_split_true_and_false_outcomes_and_skip_test_paths() {
        let coverage = parse_llvm_export(
            include_bytes!("../../tests/fixtures/llvm-branches.json"),
            &filters(),
            &[SignalFamily::Branches],
        )
        .unwrap();

        let keys = coverage
            .into_descriptors()
            .into_iter()
            .map(|descriptor| descriptor.canonical_key)
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            vec![
                "src/lib.rs:3:3-3:18#0=>false".to_owned(),
                "src/lib.rs:7:5-7:24#0=>true".to_owned(),
            ]
        );
    }

    #[test]
    fn windows_paths_are_rebased_to_workspace_relative_paths() {
        let json = br#"{
  "version":"2.0.1",
  "type":"llvm.coverage.json.export",
  "data":[
    {
      "files":[],
      "functions":[
        {
          "name":"production",
          "count":1,
          "regions":[[1,1,1,8,2,0,0,0]],
          "branches":[],
          "filenames":["C:\\repo\\src\\lib.rs"]
        }
      ],
      "totals":{}
    }
  ]
}"#;

        let coverage = parse_llvm_export(
            json,
            &CoverageFilters::new(vec![PathBuf::from("C:/repo")], Vec::new(), Vec::new()).unwrap(),
            &[SignalFamily::Regions],
        )
        .unwrap();

        assert_eq!(coverage.elements.len(), 1);
        assert_eq!(coverage.elements[0].path, PathBuf::from("src/lib.rs"));
    }

    #[test]
    fn malformed_region_arrays_return_errors_instead_of_panicking() {
        let json = br#"{
  "version":"2.0.1",
  "type":"llvm.coverage.json.export",
  "data":[
    {
      "files":[],
      "functions":[
        {
          "name":"broken",
          "count":1,
          "regions":[[1,1,1]],
          "branches":[],
          "filenames":["src/lib.rs"]
        }
      ],
      "totals":{}
    }
  ]
}"#;

        let error = parse_llvm_export(json, &filters(), &[SignalFamily::Regions]).unwrap_err();

        match error {
            CoverageParseError::InvalidRegion { .. } => {}
            other => panic!("expected invalid region error, got {other}"),
        }
    }

    #[test]
    fn structural_exclusions_read_sources_from_workspace_roots() {
        let temp = tempfile::tempdir().unwrap();
        let source_path = temp.path().join("src/lib.rs");
        std::fs::create_dir_all(source_path.parent().unwrap()).unwrap();
        std::fs::write(
            &source_path,
            r#"
fn production() {}

#[test]
fn generated_unit() {
    production();
}
"#,
        )
        .unwrap();
        let filename = source_path.to_string_lossy().replace('\\', "\\\\");
        let json = format!(
            r#"{{
  "version":"2.0.1",
  "type":"llvm.coverage.json.export",
  "data":[
    {{
      "files":[],
      "functions":[
        {{
          "name":"generated_unit",
          "count":1,
          "regions":[[5,1,7,2,1,0,0,0]],
          "branches":[],
          "filenames":["{filename}"]
        }}
      ],
      "totals":{{}}
    }}
  ]
}}"#
        );

        let coverage = parse_llvm_export(
            json.as_bytes(),
            &CoverageFilters::new(vec![temp.path().to_path_buf()], Vec::new(), Vec::new()).unwrap(),
            &[SignalFamily::Regions],
        )
        .unwrap();

        assert!(coverage.elements.is_empty());
        assert_eq!(
            coverage
                .removal_counts
                .get(&super::RemovalRule::StructuralTestCode),
            Some(&1)
        );
    }

    #[test]
    fn generated_output_filter_preserves_product_source_directories_named_out() {
        let temp = tempfile::tempdir().unwrap();
        let product_source_path = temp.path().join("src/out/product.rs");
        std::fs::create_dir_all(product_source_path.parent().unwrap()).unwrap();
        std::fs::write(&product_source_path, "pub fn product() -> bool { true }\n").unwrap();
        let generated_source_path = temp
            .path()
            .join("target/debug/build/demo-abc/out/generated.rs");
        std::fs::create_dir_all(generated_source_path.parent().unwrap()).unwrap();
        std::fs::write(
            &generated_source_path,
            "pub fn generated() -> bool { true }\n",
        )
        .unwrap();
        let product_filename = product_source_path.to_string_lossy().replace('\\', "\\\\");
        let generated_filename = generated_source_path
            .to_string_lossy()
            .replace('\\', "\\\\");
        let json = format!(
            r#"{{
  "version":"2.0.1",
  "type":"llvm.coverage.json.export",
  "data":[
    {{
      "files":[],
      "functions":[
        {{
          "name":"product",
          "count":1,
          "regions":[[1,1,1,36,1,0,0,0]],
          "branches":[],
          "filenames":["{product_filename}"]
        }},
        {{
          "name":"generated",
          "count":1,
          "regions":[[1,1,1,38,1,0,0,0]],
          "branches":[],
          "filenames":["{generated_filename}"]
        }}
      ],
      "totals":{{}}
    }}
  ]
}}"#
        );

        let coverage = parse_llvm_export(
            json.as_bytes(),
            &CoverageFilters::new(vec![temp.path().to_path_buf()], Vec::new(), Vec::new()).unwrap(),
            &[SignalFamily::Regions],
        )
        .unwrap();

        assert_eq!(coverage.elements.len(), 1);
        assert_eq!(
            coverage.elements[0].path,
            PathBuf::from("src/out/product.rs")
        );
        assert_eq!(
            coverage
                .removal_counts
                .get(&super::RemovalRule::GeneratedOutput),
            Some(&1)
        );
    }

    #[test]
    fn workspace_identity_and_package_relative_filters_cover_all_members() {
        let temp = tempfile::tempdir().unwrap();
        let member_a = temp.path().join("member-a");
        let member_b = temp.path().join("member-b");
        let a_source = member_a.join("src/lib.rs");
        let b_source = member_b.join("src/lib.rs");
        let nested_test = member_b.join("tests/nested/case.rs");
        for source in [&a_source, &b_source, &nested_test] {
            std::fs::create_dir_all(source.parent().unwrap()).unwrap();
            std::fs::write(source, "pub fn covered() -> bool { true }\n").unwrap();
        }

        let paths = [&a_source, &b_source, &nested_test]
            .map(|path| path.to_string_lossy().replace('\\', "\\\\"));
        let json = format!(
            r#"{{
  "version":"2.0.1",
  "type":"llvm.coverage.json.export",
  "data":[{{
    "functions":[
      {{"name":"a","regions":[[1,1,1,35,1,0,0,0]],"branches":[],"filenames":["{}"]}},
      {{"name":"b","regions":[[1,1,1,35,1,0,0,0]],"branches":[],"filenames":["{}"]}},
      {{"name":"test","regions":[[1,1,1,35,1,0,0,0]],"branches":[],"filenames":["{}"]}}
    ]
  }}]
}}"#,
            paths[0], paths[1], paths[2]
        );

        let coverage = parse_llvm_export(
            json.as_bytes(),
            &CoverageFilters::for_workspace(
                temp.path().to_path_buf(),
                vec![member_a, member_b],
                vec!["src/**".to_owned()],
                Vec::new(),
            )
            .unwrap(),
            &[SignalFamily::Regions],
        )
        .unwrap();

        assert_eq!(
            coverage
                .elements
                .iter()
                .map(|element| element.path.clone())
                .collect::<Vec<_>>(),
            vec![
                PathBuf::from("member-a/src/lib.rs"),
                PathBuf::from("member-b/src/lib.rs")
            ]
        );
        assert_eq!(
            coverage
                .removal_counts
                .get(&super::RemovalRule::DefaultTestPath),
            Some(&1)
        );
    }

    fn filters() -> CoverageFilters {
        CoverageFilters::new(
            vec![PathBuf::from(env!("CARGO_MANIFEST_DIR"))],
            Vec::new(),
            Vec::new(),
        )
        .unwrap()
    }
}
