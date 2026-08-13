use std::collections::{BTreeMap, BTreeSet};

use crate::model::{SignalFamily, TestKey, TestObservation};
use crate::rust::{GeneratedMutant, SourceSpan};
use crate::store::{MutantOutcome, StoredSignalElement};

use super::{OptimizationInput, find_dominated, find_mandatory};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AmbiguousMiddle {
    pub tests: BTreeSet<TestKey>,
}

pub fn ambiguous_middle(input: &OptimizationInput) -> AmbiguousMiddle {
    let mandatory = find_mandatory(input);
    let dominated = find_dominated(input);
    let tests = input
        .tests
        .iter()
        .map(|test| &test.key)
        .filter(|key| !mandatory.contains(key) && !dominated.contains_key(key))
        .cloned()
        .collect();
    AmbiguousMiddle { tests }
}

/// Maps the ambiguous-middle bucket's test observations to the (file,
/// source-span) pairs they cover, using the campaign's stored signal-element
/// display data to translate opaque region/branch ids into source
/// locations.
pub fn covered_spans(
    bucket: &AmbiguousMiddle,
    observations: &[TestObservation],
    signal_elements: &[StoredSignalElement],
) -> Vec<(String, SourceSpan)> {
    let covered_ids: BTreeSet<(SignalFamily, u32)> = observations
        .iter()
        .filter(|observation| bucket.tests.contains(&observation.key))
        .flat_map(|observation| {
            observation
                .signals
                .iter()
                .flat_map(|(family, ids)| ids.iter().map(move |id| (*family, *id)))
        })
        .collect();

    let mut spans: Vec<(String, SourceSpan)> = signal_elements
        .iter()
        .filter(|element| covered_ids.contains(&(element.family, element.element_id)))
        .filter_map(|element| span_from_display(&element.display))
        .collect();
    spans.sort();
    spans.dedup();
    spans
}

/// Per-test variant of [`covered_spans`]: the (file, span) pairs each
/// individual bucket test covers, keyed by test.
///
/// Deciding which tests a given mutant is applicable to needs per-test
/// spans, not the bucket-wide union [`covered_spans`] returns: the union
/// would make every bucket test a candidate for every mutant the bucket
/// touches anywhere, so tests that never execute the mutated code would be
/// counted as applicable and (inevitably) as not killing it -- diluting
/// every test's kill rate with mutants its own coverage never reached.
pub fn covered_spans_by_test(
    bucket: &AmbiguousMiddle,
    observations: &[TestObservation],
    signal_elements: &[StoredSignalElement],
) -> BTreeMap<TestKey, Vec<(String, SourceSpan)>> {
    let by_element: BTreeMap<(SignalFamily, u32), (String, SourceSpan)> = signal_elements
        .iter()
        .filter_map(|element| {
            span_from_display(&element.display)
                .map(|span| ((element.family, element.element_id), span))
        })
        .collect();

    observations
        .iter()
        .filter(|observation| bucket.tests.contains(&observation.key))
        .map(|observation| {
            let mut spans: Vec<(String, SourceSpan)> = observation
                .signals
                .iter()
                .flat_map(|(family, ids)| ids.iter().map(move |id| (*family, *id)))
                .filter_map(|element| by_element.get(&element).cloned())
                .collect();
            spans.sort();
            spans.dedup();
            (observation.key.clone(), spans)
        })
        .collect()
}

fn span_from_display(display: &BTreeMap<String, String>) -> Option<(String, SourceSpan)> {
    let path = display.get("path")?.clone();
    let start_line = display.get("start_line")?.parse().ok()?;
    let start_col = display.get("start_col")?.parse().ok()?;
    let end_line = display.get("end_line")?.parse().ok()?;
    let end_col = display.get("end_col")?.parse().ok()?;
    Some((
        path,
        SourceSpan::new(start_line, start_col, end_line, end_col),
    ))
}

/// Filters cargo-mutants' full mutant list down to just the mutants whose
/// own span overlaps at least one of the given (file, span) pairs.
pub fn candidate_mutants(
    mutants: &[GeneratedMutant],
    spans: &[(String, SourceSpan)],
) -> Vec<GeneratedMutant> {
    mutants
        .iter()
        .filter(|mutant| {
            spans
                .iter()
                .any(|(file, span)| *file == mutant.file && span.overlaps(mutant.span))
        })
        .cloned()
        .collect()
}

/// Caps `mutants` at `budget`, sampling deterministically so repeated
/// `mutate` runs on an unchanged campaign sample the same subset. The
/// sample is keyed by a hash of `(campaign_id, mutant_id)` -- not by
/// mutant discovery order, so it doesn't depend on filesystem iteration
/// order -- and not by any random seed, so the sample stays stable across
/// runs and processes for the same campaign id.
pub fn apply_budget(
    mut mutants: Vec<GeneratedMutant>,
    budget: usize,
    campaign_id: &str,
) -> (Vec<GeneratedMutant>, usize) {
    if mutants.len() <= budget {
        return (mutants, 0);
    }

    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    mutants.sort_by_key(|mutant| {
        let mut hasher = DefaultHasher::new();
        campaign_id.hash(&mut hasher);
        mutant.mutant_id.hash(&mut hasher);
        hasher.finish()
    });
    let dropped = mutants.len() - budget;
    mutants.truncate(budget);
    mutants.sort_by(|a, b| a.mutant_id.cmp(&b.mutant_id)); // restore deterministic output order
    (mutants, dropped)
}

pub fn quality_scores(results: &[(String, TestKey, MutantOutcome)]) -> BTreeMap<TestKey, f64> {
    let mut tallies: BTreeMap<TestKey, (u32, u32)> = BTreeMap::new(); // (kills, applicable)
    for (_, key, outcome) in results {
        let entry = tallies.entry(key.clone()).or_default();
        entry.1 += 1;
        if *outcome == MutantOutcome::Killed {
            entry.0 += 1;
        }
    }
    tallies
        .into_iter()
        .map(|(key, (killed, applicable))| (key, f64::from(killed) / f64::from(applicable)))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use roaring::RoaringBitmap;

    use crate::model::{BuildPlatform, Outcome, SignalFamily, TestKey, TestObservation};
    use crate::optimize::{OptimizationInput, OptimizationTest};
    use crate::rust::{GeneratedMutant, SourceSpan};
    use crate::store::{MutantOutcome, StoredSignalElement};

    use super::{
        AmbiguousMiddle, ambiguous_middle, apply_budget, candidate_mutants, covered_spans,
        covered_spans_by_test, quality_scores,
    };

    fn key(name: &str) -> TestKey {
        TestKey {
            package_id: "pkg".to_owned(),
            target_kind: "lib".to_owned(),
            target_name: "suite".to_owned(),
            binary_id: "suite".to_owned(),
            name: name.to_owned(),
            build_platform: BuildPlatform::Host,
        }
    }

    fn bitmap(values: &[u32]) -> RoaringBitmap {
        values.iter().copied().collect()
    }

    fn test(name: &str, regions: &[u32]) -> OptimizationTest {
        OptimizationTest {
            key: key(name),
            cost_ms: 1,
            stability_samples: 0,
            mutation_quality: None,
            signals: BTreeMap::from([(SignalFamily::Regions, bitmap(regions))]),
        }
    }

    #[test]
    fn mandatory_and_dominated_tests_are_excluded_overlapping_tests_are_included() {
        let tests = vec![
            test("sole_provider", &[0, 1, 3]), // mandatory: sole provider of region 0
            test("overlap_a", &[1, 2]), // ambiguous middle: regions 1,2 shared with other tests
            test("overlap_b", &[2, 3]), // ambiguous middle: regions 2,3 shared with other tests
            test("strict_subset", &[2]), // dominated: strict subset of both overlap_a and overlap_b
        ];
        let universe = BTreeMap::from([(SignalFamily::Regions, bitmap(&[0, 1, 2, 3]))]);
        let input = OptimizationInput { tests, universe };

        let bucket = ambiguous_middle(&input);

        assert_eq!(
            bucket.tests,
            std::collections::BTreeSet::from([key("overlap_a"), key("overlap_b")])
        );
    }

    fn observation(key: TestKey, region_ids: &[u32]) -> TestObservation {
        TestObservation {
            key,
            outcome: Outcome::Passed,
            duration_ms: 1,
            instrumented_duration_ms: Some(1),
            signals: BTreeMap::from([(SignalFamily::Regions, region_ids.to_vec())]),
        }
    }

    fn element(id: u32, file: &str, start_line: u32, end_line: u32) -> StoredSignalElement {
        StoredSignalElement {
            family: SignalFamily::Regions,
            element_id: id,
            canonical_key: format!("{file}:{start_line}:1-{end_line}:1#0"),
            display: BTreeMap::from([
                ("path".to_owned(), file.to_owned()),
                ("start_line".to_owned(), start_line.to_string()),
                ("start_col".to_owned(), "1".to_owned()),
                ("end_line".to_owned(), end_line.to_string()),
                ("end_col".to_owned(), "1".to_owned()),
            ]),
        }
    }

    fn mutant(id: &str, file: &str, start_line: u32, end_line: u32) -> GeneratedMutant {
        GeneratedMutant {
            mutant_id: id.to_owned(),
            file: file.to_owned(),
            span: SourceSpan::new(start_line, 1, end_line, 1),
            genre: "FnValue".to_owned(),
            diff: "diff".to_owned(),
        }
    }

    #[test]
    fn covered_spans_only_includes_bucket_tests_regions() {
        let bucket = AmbiguousMiddle {
            tests: std::collections::BTreeSet::from([key("in_bucket")]),
        };
        let observations = vec![
            observation(key("in_bucket"), &[1]),
            observation(key("not_in_bucket"), &[2]),
        ];
        let elements = vec![
            element(1, "src/lib.rs", 10, 12),
            element(2, "src/lib.rs", 50, 52),
        ];

        let spans = covered_spans(&bucket, &observations, &elements);

        assert_eq!(
            spans,
            vec![("src/lib.rs".to_owned(), SourceSpan::new(10, 1, 12, 1))]
        );
    }

    #[test]
    fn covered_spans_by_test_keeps_each_bucket_tests_spans_separate() {
        let bucket = AmbiguousMiddle {
            tests: std::collections::BTreeSet::from([key("first"), key("second")]),
        };
        let observations = vec![
            observation(key("first"), &[1]),
            observation(key("second"), &[2]),
            observation(key("not_in_bucket"), &[1, 2]),
        ];
        let elements = vec![
            element(1, "src/lib.rs", 10, 12),
            element(2, "src/lib.rs", 50, 52),
        ];

        let by_test = covered_spans_by_test(&bucket, &observations, &elements);

        assert_eq!(
            by_test,
            BTreeMap::from([
                (
                    key("first"),
                    vec![("src/lib.rs".to_owned(), SourceSpan::new(10, 1, 12, 1))]
                ),
                (
                    key("second"),
                    vec![("src/lib.rs".to_owned(), SourceSpan::new(50, 1, 52, 1))]
                ),
            ]),
            "a test must only be credited with the spans it covers itself"
        );
    }

    #[test]
    fn candidate_mutants_keeps_only_overlapping_ones() {
        let spans = vec![("src/lib.rs".to_owned(), SourceSpan::new(10, 1, 12, 1))];
        let mutants = vec![
            mutant("m1", "src/lib.rs", 11, 11),   // overlaps
            mutant("m2", "src/lib.rs", 100, 101), // no overlap
            mutant("m3", "src/other.rs", 11, 11), // different file
        ];

        let candidates = candidate_mutants(&mutants, &spans);

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].mutant_id, "m1");
    }

    #[test]
    fn budget_sampling_is_deterministic_for_the_same_campaign_id() {
        let mutants: Vec<_> = (0..50)
            .map(|i| mutant(&format!("m{i}"), "src/lib.rs", i, i))
            .collect();

        let (first, dropped_first) = apply_budget(mutants.clone(), 10, "campaign-x");
        let (second, dropped_second) = apply_budget(mutants.clone(), 10, "campaign-x");
        let (different, _) = apply_budget(mutants, 10, "campaign-y");

        assert_eq!(first.len(), 10);
        assert_eq!(dropped_first, 40);
        assert_eq!(dropped_second, 40);
        assert_eq!(
            first.iter().map(|m| &m.mutant_id).collect::<Vec<_>>(),
            second.iter().map(|m| &m.mutant_id).collect::<Vec<_>>(),
            "same campaign id must sample the same subset"
        );
        assert_ne!(
            first.iter().map(|m| &m.mutant_id).collect::<Vec<_>>(),
            different.iter().map(|m| &m.mutant_id).collect::<Vec<_>>(),
            "different campaign ids should (almost certainly) sample differently"
        );
    }

    #[test]
    fn budget_larger_than_the_bucket_keeps_everything() {
        let mutants = vec![mutant("m1", "src/lib.rs", 1, 1)];
        let (kept, dropped) = apply_budget(mutants, 300, "campaign-x");
        assert_eq!(kept.len(), 1);
        assert_eq!(dropped, 0);
    }

    #[test]
    fn quality_scores_computes_kill_rate_per_test() {
        let results = vec![
            ("m1".to_owned(), key("strong"), MutantOutcome::Killed),
            ("m2".to_owned(), key("strong"), MutantOutcome::Killed),
            ("m3".to_owned(), key("strong"), MutantOutcome::Survived),
            ("m1".to_owned(), key("weak"), MutantOutcome::Survived),
            ("m2".to_owned(), key("weak"), MutantOutcome::Survived),
            ("m3".to_owned(), key("weak"), MutantOutcome::Survived),
        ];

        let scores = quality_scores(&results);

        assert!((scores[&key("strong")] - (2.0 / 3.0)).abs() < 1e-9);
        assert!((scores[&key("weak")] - 0.0).abs() < 1e-9);
        assert_eq!(scores.get(&key("never_scored")), None);
    }
}
