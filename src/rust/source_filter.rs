use std::fmt;
use std::path::Path;

use proc_macro2::LineColumn;
use serde::{Deserialize, Serialize};
use syn::parse::Parser;
use syn::spanned::Spanned;
use syn::visit::Visit;
use syn::{Attribute, Meta, punctuated::Punctuated};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct SourceSpan {
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
}

impl SourceSpan {
    pub fn new(start_line: u32, start_col: u32, end_line: u32, end_col: u32) -> Self {
        Self {
            start_line,
            start_col,
            end_line,
            end_col,
        }
    }

    pub fn point(line: u32, col: u32) -> Self {
        Self::new(line, col, line, col)
    }

    fn from_spanned(node: &impl Spanned) -> Self {
        let span = node.span();
        Self::from_line_columns(span.start(), span.end())
    }

    fn from_line_columns(start: LineColumn, end: LineColumn) -> Self {
        Self::new(
            to_u32(start.line),
            to_one_based_u32(start.column),
            to_u32(end.line),
            to_one_based_u32(end.column),
        )
    }

    pub fn contains(&self, position: SourceSpan) -> bool {
        self.contains_line_col(position.start_line, position.start_col)
    }

    pub fn contains_line_col(&self, line: u32, col: u32) -> bool {
        (line, col) >= (self.start_line, self.start_col)
            && (line, col) <= (self.end_line, self.end_col)
    }

    pub fn overlaps(&self, other: SourceSpan) -> bool {
        (self.start_line, self.start_col) <= (other.end_line, other.end_col)
            && (other.start_line, other.start_col) <= (self.end_line, self.end_col)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExclusionIndex {
    spans: Vec<SourceSpan>,
}

impl ExclusionIndex {
    pub fn new(mut spans: Vec<SourceSpan>) -> Self {
        spans.sort();
        spans.dedup();
        Self { spans }
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub fn len(&self) -> usize {
        self.spans.len()
    }

    pub fn spans(&self) -> &[SourceSpan] {
        &self.spans
    }

    pub fn contains(&self, position: SourceSpan) -> bool {
        self.spans.iter().any(|span| span.contains(position))
    }

    pub fn overlaps(&self, span: SourceSpan) -> bool {
        self.spans.iter().any(|excluded| excluded.overlaps(span))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SourceFilterError {
    #[error("failed to parse Rust source in {path}: {source}")]
    Parse {
        path: String,
        #[source]
        source: syn::Error,
    },
}

pub fn build_exclusion_index(
    path: &Path,
    source: &str,
) -> Result<ExclusionIndex, SourceFilterError> {
    let syntax = syn::parse_file(source).map_err(|source| SourceFilterError::Parse {
        path: path.display().to_string(),
        source,
    })?;
    let mut visitor = TestCodeVisitor::default();
    visitor.visit_file(&syntax);
    Ok(ExclusionIndex::new(visitor.excluded))
}

#[derive(Default)]
struct TestCodeVisitor {
    excluded: Vec<SourceSpan>,
}

impl<'ast> Visit<'ast> for TestCodeVisitor {
    fn visit_item(&mut self, node: &'ast syn::Item) {
        if item_attrs(node).iter().any(cfg_is_positive_test) {
            self.excluded.push(SourceSpan::from_spanned(node));
            return;
        }
        syn::visit::visit_item(self, node);
    }

    fn visit_item_mod(&mut self, node: &'ast syn::ItemMod) {
        if node.attrs.iter().any(cfg_is_positive_test) {
            self.excluded.push(SourceSpan::from_spanned(node));
            return;
        }
        syn::visit::visit_item_mod(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        if node.attrs.iter().any(attribute_path_ends_in_test) {
            self.excluded.push(SourceSpan::from_spanned(node));
            return;
        }
        syn::visit::visit_item_fn(self, node);
    }

    fn visit_impl_item(&mut self, node: &'ast syn::ImplItem) {
        if impl_item_attrs(node).iter().any(cfg_is_positive_test) {
            self.excluded.push(SourceSpan::from_spanned(node));
            return;
        }
        syn::visit::visit_impl_item(self, node);
    }

    fn visit_trait_item(&mut self, node: &'ast syn::TraitItem) {
        if trait_item_attrs(node).iter().any(cfg_is_positive_test) {
            self.excluded.push(SourceSpan::from_spanned(node));
            return;
        }
        syn::visit::visit_trait_item(self, node);
    }

    fn visit_foreign_item(&mut self, node: &'ast syn::ForeignItem) {
        if foreign_item_attrs(node).iter().any(cfg_is_positive_test) {
            self.excluded.push(SourceSpan::from_spanned(node));
            return;
        }
        syn::visit::visit_foreign_item(self, node);
    }
}

fn item_attrs(item: &syn::Item) -> &[Attribute] {
    match item {
        syn::Item::Const(item) => &item.attrs,
        syn::Item::Enum(item) => &item.attrs,
        syn::Item::ExternCrate(item) => &item.attrs,
        syn::Item::Fn(item) => &item.attrs,
        syn::Item::ForeignMod(item) => &item.attrs,
        syn::Item::Impl(item) => &item.attrs,
        syn::Item::Macro(item) => &item.attrs,
        syn::Item::Mod(item) => &item.attrs,
        syn::Item::Static(item) => &item.attrs,
        syn::Item::Struct(item) => &item.attrs,
        syn::Item::Trait(item) => &item.attrs,
        syn::Item::TraitAlias(item) => &item.attrs,
        syn::Item::Type(item) => &item.attrs,
        syn::Item::Union(item) => &item.attrs,
        syn::Item::Use(item) => &item.attrs,
        syn::Item::Verbatim(_) => &[],
        _ => &[],
    }
}

fn impl_item_attrs(item: &syn::ImplItem) -> &[Attribute] {
    match item {
        syn::ImplItem::Const(item) => &item.attrs,
        syn::ImplItem::Fn(item) => &item.attrs,
        syn::ImplItem::Type(item) => &item.attrs,
        syn::ImplItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}

fn trait_item_attrs(item: &syn::TraitItem) -> &[Attribute] {
    match item {
        syn::TraitItem::Const(item) => &item.attrs,
        syn::TraitItem::Fn(item) => &item.attrs,
        syn::TraitItem::Type(item) => &item.attrs,
        syn::TraitItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}

fn foreign_item_attrs(item: &syn::ForeignItem) -> &[Attribute] {
    match item {
        syn::ForeignItem::Fn(item) => &item.attrs,
        syn::ForeignItem::Static(item) => &item.attrs,
        syn::ForeignItem::Type(item) => &item.attrs,
        syn::ForeignItem::Macro(item) => &item.attrs,
        _ => &[],
    }
}

fn cfg_is_positive_test(attribute: &Attribute) -> bool {
    if !attribute.path().is_ident("cfg") {
        return false;
    }

    attribute
        .parse_args::<Meta>()
        .is_ok_and(|meta| meta_is_positive_test(&meta))
}

fn meta_is_positive_test(meta: &Meta) -> bool {
    match meta {
        Meta::Path(path) => path.is_ident("test"),
        Meta::List(list) if list.path.is_ident("not") => false,
        // `all(...)` requires `test` when any conjunct requires it.
        Meta::List(list) if list.path.is_ident("all") => {
            parse_cfg_children(list).is_ok_and(|items| items.iter().any(meta_is_positive_test))
        }
        // `any(...)` requires `test` only when every alternative requires it;
        // otherwise the item can compile in production (e.g. via a feature).
        Meta::List(list) if list.path.is_ident("any") => parse_cfg_children(list)
            .is_ok_and(|items| !items.is_empty() && items.iter().all(meta_is_positive_test)),
        Meta::List(_) | Meta::NameValue(_) => false,
    }
}

fn parse_cfg_children(list: &syn::MetaList) -> syn::Result<Punctuated<Meta, syn::Token![,]>> {
    let parser = Punctuated::<Meta, syn::Token![,]>::parse_terminated;
    parser.parse2(list.tokens.clone())
}

fn attribute_path_ends_in_test(attribute: &Attribute) -> bool {
    attribute
        .path()
        .segments
        .last()
        .is_some_and(|segment| segment.ident == "test")
}

fn to_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn to_one_based_u32(value: usize) -> u32 {
    u32::try_from(value.saturating_add(1)).unwrap_or(u32::MAX)
}

impl fmt::Display for SourceSpan {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}:{}-{}:{}",
            self.start_line, self.start_col, self.end_line, self.end_col
        )
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{SourceSpan, build_exclusion_index};

    #[test]
    fn excludes_cfg_test_modules_and_test_functions_but_not_production_items() {
        let source = r#"
fn production() -> bool { true }

#[cfg(test)]
mod tests {
    #[test]
    fn unit() {
        assert!(super::production());
    }
}

#[test]
fn top_level_test() {
    assert!(production());
}

#[tokio::test]
async fn async_test() {
    assert!(production());
}
"#;

        let index = build_exclusion_index(Path::new("src/lib.rs"), source).unwrap();

        assert!(!index.contains(position_of(source, "production() ->")));
        assert!(index.contains(position_of(source, "fn unit")));
        assert!(index.contains(position_of(source, "fn top_level_test")));
        assert!(index.contains(position_of(source, "fn async_test")));
    }

    #[test]
    fn cfg_positive_test_detection_handles_all_and_any_but_not_not() {
        let source = r#"
#[cfg(all(unix, test))]
mod all_tests {
    fn helper() {}
}

#[cfg(any(feature = "special", test))]
mod maybe_production {
    fn helper() {}
}

#[cfg(any(test))]
mod any_only_test {
    fn helper() {}
}

#[cfg(not(test))]
mod production_only {
    fn helper() {}
}
"#;

        let index = build_exclusion_index(Path::new("src/lib.rs"), source).unwrap();

        assert!(index.contains(position_of(source, "mod all_tests")));
        assert!(!index.contains(position_of(source, "mod maybe_production")));
        assert!(index.contains(position_of(source, "mod any_only_test")));
        assert!(!index.contains(position_of(source, "mod production_only")));
    }

    #[test]
    fn excludes_non_module_items_with_positive_cfg_test() {
        let source = r#"
#[cfg(test)]
fn test_helper() {}

#[cfg(all(feature = "fast", test))]
struct TestFixture;

#[cfg(any(feature = "fast", test))]
const MAYBE_PRODUCTION_TIMEOUT: u64 = 10;

#[cfg(not(test))]
fn production_when_not_testing() {}

fn production() {}
"#;

        let index = build_exclusion_index(Path::new("src/lib.rs"), source).unwrap();

        assert!(index.contains(position_of(source, "fn test_helper")));
        assert!(index.contains(position_of(source, "struct TestFixture")));
        assert!(!index.contains(position_of(source, "const MAYBE_PRODUCTION_TIMEOUT")));
        assert!(!index.contains(position_of(source, "fn production_when_not_testing")));
        assert!(!index.contains(position_of(source, "fn production()")));
    }

    #[test]
    fn excludes_test_gated_associated_and_trait_items() {
        let source = r#"
struct S;

impl S {
    #[cfg(test)]
    fn test_helper(&self) {}

    fn production_method(&self) {}
}

trait T {
    #[cfg(test)]
    fn trait_test_helper() {}

    fn trait_production();
}

extern "C" {
    #[cfg(test)]
    fn foreign_test_helper();

    fn foreign_production();
}
"#;

        let index = build_exclusion_index(Path::new("src/lib.rs"), source).unwrap();

        assert!(index.contains(position_of(source, "fn test_helper")));
        assert!(!index.contains(position_of(source, "fn production_method")));
        assert!(index.contains(position_of(source, "fn trait_test_helper")));
        assert!(!index.contains(position_of(source, "fn trait_production")));
        assert!(index.contains(position_of(source, "fn foreign_test_helper")));
        assert!(!index.contains(position_of(source, "fn foreign_production")));
    }

    #[test]
    fn overlapping_spans_report_overlap_regardless_of_order() {
        let a = SourceSpan::new(10, 1, 15, 5);
        let b = SourceSpan::new(12, 1, 20, 1);
        let disjoint = SourceSpan::new(30, 1, 35, 1);

        assert!(a.overlaps(b));
        assert!(b.overlaps(a));
        assert!(!a.overlaps(disjoint));
        assert!(!disjoint.overlaps(a));
    }

    #[test]
    fn touching_at_a_single_point_counts_as_overlap() {
        let a = SourceSpan::new(1, 1, 5, 10);
        let b = SourceSpan::new(5, 10, 8, 1);

        assert!(a.overlaps(b));
    }

    fn position_of(source: &str, needle: &str) -> SourceSpan {
        let offset = source
            .find(needle)
            .unwrap_or_else(|| panic!("missing `{needle}`"));
        let prefix = &source[..offset];
        let line = prefix.bytes().filter(|byte| *byte == b'\n').count() as u32 + 1;
        let column = prefix
            .rsplit('\n')
            .next()
            .expect("prefix should always have a trailing segment")
            .chars()
            .count() as u32
            + 1;
        SourceSpan::point(line, column)
    }
}
