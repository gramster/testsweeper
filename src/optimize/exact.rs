use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, hash_map::DefaultHasher};
use std::hash::{Hash, Hasher};

use roaring::RoaringBitmap;

use crate::model::{SignalFamily, TestKey};

use super::OptimizeError;

pub type SignalSet = BTreeMap<SignalFamily, RoaringBitmap>;

#[derive(Clone, Debug, PartialEq)]
pub struct OptimizationTest {
    pub key: TestKey,
    pub cost_ms: u64,
    pub stability_samples: u32,
    /// Mutation-kill quality (kills / applicable mutants) from a prior
    /// `mutate` run, if one has been run for this campaign. `None` means
    /// no mutation data exists; such tests fall through to the existing
    /// stability/key tie-break unchanged.
    pub mutation_quality: Option<f64>,
    pub signals: SignalSet,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OptimizationInput {
    pub tests: Vec<OptimizationTest>,
    pub universe: SignalSet,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExactResult {
    pub selected: Vec<TestKey>,
    pub selection_order: Vec<TestKey>,
    pub covered: SignalSet,
    pub covered_regions: RoaringBitmap,
    pub estimated_work_ms: u64,
}

impl ExactResult {
    pub fn selected_keys(&self) -> Vec<String> {
        self.selected.iter().map(|key| key.name.clone()).collect()
    }
}

/// Maps every signal element that has exactly one distinct providing test to
/// the key of that sole provider. This single O(total elements) scan is the
/// shared basis for both `find_mandatory` (which tests are mandatory) and
/// per-test unique-provider summaries (how many elements a mandatory test
/// uniquely provides), so callers needing both never pay for the scan twice.
pub fn unique_element_providers(
    input: &OptimizationInput,
) -> BTreeMap<(SignalFamily, u32), TestKey> {
    #[derive(Clone, Copy)]
    struct Providers {
        first_index: usize,
        multiple_distinct_keys: bool,
    }

    let mut providers = BTreeMap::<(SignalFamily, u32), Providers>::new();

    for (test_index, test) in input.tests.iter().enumerate() {
        for family in active_families(input) {
            if let Some(signals) = test.signals.get(&family) {
                for element in signals.iter() {
                    providers
                        .entry((family, element))
                        .and_modify(|provider| {
                            provider.multiple_distinct_keys |=
                                input.tests[provider.first_index].key != test.key;
                        })
                        .or_insert(Providers {
                            first_index: test_index,
                            multiple_distinct_keys: false,
                        });
                }
            }
        }
    }

    providers
        .into_iter()
        .filter(|(_, provider)| !provider.multiple_distinct_keys)
        .map(|(element, provider)| (element, input.tests[provider.first_index].key.clone()))
        .collect()
}

pub fn find_mandatory(input: &OptimizationInput) -> BTreeSet<TestKey> {
    unique_element_providers(input).into_values().collect()
}

pub fn find_dominated(input: &OptimizationInput) -> BTreeMap<TestKey, TestKey> {
    if has_equal_signal_shape(input) {
        return find_dominated_equal_shape(input);
    }

    find_dominated_general(input)
}

fn find_dominated_equal_shape(input: &OptimizationInput) -> BTreeMap<TestKey, TestKey> {
    let mut buckets = HashMap::<u64, Vec<Vec<usize>>>::new();
    let families = active_families(input);
    for (test_index, test) in input.tests.iter().enumerate() {
        let mut hasher = DefaultHasher::new();
        for family in &families {
            match family {
                SignalFamily::Regions => 0_u8,
                SignalFamily::Branches => 1_u8,
            }
            .hash(&mut hasher);
            if let Some(signals) = test.signals.get(family) {
                signals.len().hash(&mut hasher);
                for element in signals {
                    element.hash(&mut hasher);
                }
            } else {
                0_u64.hash(&mut hasher);
            }
        }
        let groups = buckets.entry(hasher.finish()).or_default();
        if let Some(group) = groups
            .iter_mut()
            .find(|group| same_active_signals(&input.tests[group[0]], test, &families))
        {
            group.push(test_index);
        } else {
            groups.push(vec![test_index]);
        }
    }

    let mut dominated = BTreeMap::new();
    for group in buckets.into_values().flatten() {
        if group.len() < 2 {
            continue;
        }
        for candidate_index in group.iter().copied() {
            let candidate = &input.tests[candidate_index];
            let dominator = group
                .iter()
                .copied()
                .map(|other_index| &input.tests[other_index])
                .filter(|other| other.key != candidate.key)
                .filter(|other| dominates(other, candidate, input))
                .min_by(|left, right| crate::optimize::preferred_test_order(left, right));
            if let Some(dominator) = dominator {
                dominated.insert(candidate.key.clone(), dominator.key.clone());
            }
        }
    }
    dominated
}

fn same_active_signals(
    left: &OptimizationTest,
    right: &OptimizationTest,
    families: &[SignalFamily],
) -> bool {
    families.iter().all(
        |family| match (left.signals.get(family), right.signals.get(family)) {
            (Some(left), Some(right)) => left == right,
            (Some(signals), None) | (None, Some(signals)) => signals.is_empty(),
            (None, None) => true,
        },
    )
}

fn find_dominated_general(input: &OptimizationInput) -> BTreeMap<TestKey, TestKey> {
    let mut dominated = BTreeMap::new();

    for candidate in &input.tests {
        let dominator = input
            .tests
            .iter()
            .filter(|other| other.key != candidate.key)
            .filter(|other| dominates(other, candidate, input))
            .min_by(|left, right| crate::optimize::preferred_test_order(left, right));

        if let Some(dominator) = dominator {
            dominated.insert(candidate.key.clone(), dominator.key.clone());
        }
    }

    dominated
}

fn has_equal_signal_shape(input: &OptimizationInput) -> bool {
    let Some(first) = input.tests.first() else {
        return true;
    };
    let families = active_families(input);
    let first_shape = families
        .iter()
        .map(|family| first.signals.get(family).map_or(0, RoaringBitmap::len))
        .collect::<Vec<_>>();
    input.tests.iter().skip(1).all(|test| {
        families
            .iter()
            .map(|family| test.signals.get(family).map_or(0, RoaringBitmap::len))
            .eq(first_shape.iter().copied())
    })
}

pub fn build_exact(input: &OptimizationInput) -> Result<ExactResult, OptimizeError> {
    validate_input(input)?;

    let mandatory = find_mandatory(input);
    let dominated = find_dominated(input);
    let mut selected = input
        .tests
        .iter()
        .filter(|test| mandatory.contains(&test.key))
        .map(|test| test.key.clone())
        .collect::<Vec<_>>();
    selected.sort();

    let mut covered = union_for(input, &selected);
    let mut uncovered = subtract_sets(&input.universe, &covered);
    let mut selected_set = selected.iter().cloned().collect::<BTreeSet<_>>();
    let preference_ranks = preference_ranks(input);
    let mut candidates = input
        .tests
        .iter()
        .enumerate()
        .filter(|(_, test)| !selected_set.contains(&test.key))
        .filter(|(_, test)| !dominated.contains_key(&test.key))
        .filter_map(|(index, test)| {
            let score = marginal_score(test, &uncovered, &input.universe);
            (score > 0.0).then_some(ScoredTest {
                index,
                score,
                preference_rank: preference_ranks[index],
                revision: 0,
            })
        })
        .collect::<BinaryHeap<_>>();
    let mut revision = 0;

    while !is_empty_signal_set(&uncovered) {
        let Some(mut candidate) = candidates.pop() else {
            return Err(OptimizeError::IncompleteCoverage);
        };
        let next = &input.tests[candidate.index];
        if selected_set.contains(&next.key) {
            continue;
        }
        if candidate.revision != revision {
            candidate.score = marginal_score(next, &uncovered, &input.universe);
            candidate.revision = revision;
            if candidate.score > 0.0 {
                candidates.push(candidate);
            }
            continue;
        }

        selected.push(next.key.clone());
        selected_set.insert(next.key.clone());
        for family in active_families(input) {
            if let Some(signals) = next.signals.get(&family) {
                *covered.entry(family).or_default() |= signals;
                *uncovered.entry(family).or_default() -= signals;
            }
        }
        revision += 1;
    }

    reverse_delete(input, &mandatory, &mut selected);
    let selection_order = selected.clone();
    selected.sort();
    covered = union_for(input, &selected);

    Ok(ExactResult {
        selection_order,
        covered_regions: covered
            .get(&SignalFamily::Regions)
            .cloned()
            .unwrap_or_default(),
        estimated_work_ms: selected
            .iter()
            .map(|key| {
                input
                    .tests
                    .iter()
                    .find(|test| test.key == *key)
                    .map(|test| test.cost_ms.max(1))
                    .unwrap_or(0)
            })
            .sum(),
        selected,
        covered,
    })
}

#[derive(Clone, Copy, Debug)]
struct ScoredTest {
    index: usize,
    score: f64,
    preference_rank: usize,
    revision: usize,
}

impl PartialEq for ScoredTest {
    fn eq(&self, other: &Self) -> bool {
        self.score.total_cmp(&other.score) == Ordering::Equal
            && self.preference_rank == other.preference_rank
            && self.index == other.index
    }
}

impl Eq for ScoredTest {}

impl PartialOrd for ScoredTest {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ScoredTest {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .total_cmp(&other.score)
            .then_with(|| other.preference_rank.cmp(&self.preference_rank))
            .then_with(|| other.index.cmp(&self.index))
    }
}

fn preference_ranks(input: &OptimizationInput) -> Vec<usize> {
    let mut preferred = (0..input.tests.len()).collect::<Vec<_>>();
    preferred.sort_by(|left, right| {
        crate::optimize::preferred_test_order(&input.tests[*left], &input.tests[*right])
            .then_with(|| right.cmp(left))
    });
    let mut ranks = vec![0; input.tests.len()];
    for (rank, index) in preferred.into_iter().enumerate() {
        ranks[index] = rank;
    }
    ranks
}

pub fn marginal_score(test: &OptimizationTest, uncovered: &SignalSet, universe: &SignalSet) -> f64 {
    let utility = active_families_from(universe)
        .into_iter()
        .map(|family| {
            let gained = test
                .signals
                .get(&family)
                .and_then(|signals| {
                    uncovered
                        .get(&family)
                        .map(|remaining| signals.intersection_len(remaining))
                })
                .unwrap_or(0) as f64;
            let family_size = universe
                .get(&family)
                .map(|signals| signals.len())
                .unwrap_or(0)
                .max(1) as f64;
            gained / family_size
        })
        .sum::<f64>();

    utility / test.cost_ms.max(1) as f64
}

fn validate_input(input: &OptimizationInput) -> Result<(), OptimizeError> {
    if input.tests.is_empty() {
        return Err(OptimizeError::EmptyCatalog);
    }

    if is_empty_signal_set(&input.universe) {
        return Err(OptimizeError::EmptyUniverse);
    }

    Ok(())
}

fn dominates(left: &OptimizationTest, right: &OptimizationTest, input: &OptimizationInput) -> bool {
    if left.cost_ms > right.cost_ms {
        return false;
    }

    let mut strict_superset = false;

    for family in active_families(input) {
        let left_signals = left.signals.get(&family).cloned().unwrap_or_default();
        let right_signals = right.signals.get(&family).cloned().unwrap_or_default();

        if !right_signals.is_subset(&left_signals) {
            return false;
        }

        if left_signals != right_signals {
            strict_superset = true;
        }
    }

    strict_superset
        || left.cost_ms < right.cost_ms
        || (left.cost_ms == right.cost_ms
            && left.signals == right.signals
            && crate::optimize::preferred_test_order(left, right) == Ordering::Less)
}

fn reverse_delete(
    input: &OptimizationInput,
    mandatory: &BTreeSet<TestKey>,
    selected: &mut Vec<TestKey>,
) {
    let first_test_by_key = input
        .tests
        .iter()
        .enumerate()
        .rev()
        .map(|(index, test)| (&test.key, index))
        .collect::<BTreeMap<_, _>>();
    let mut selected_providers = BTreeMap::<(SignalFamily, u32), usize>::new();
    for key in selected.iter() {
        let test = &input.tests[first_test_by_key[key]];
        for family in active_families(input) {
            if let Some(signals) = test.signals.get(&family) {
                for element in signals {
                    *selected_providers.entry((family, element)).or_default() += 1;
                }
            }
        }
    }

    let mut index = selected.len();
    while index > 0 {
        index -= 1;
        if mandatory.contains(&selected[index]) {
            continue;
        }

        let test = &input.tests[first_test_by_key[&selected[index]]];
        let removable = active_families(input).into_iter().all(|family| {
            test.signals.get(&family).is_none_or(|signals| {
                signals.iter().all(|element| {
                    selected_providers
                        .get(&(family, element))
                        .copied()
                        .unwrap_or(0)
                        >= 2
                })
            })
        });
        if !removable {
            continue;
        }

        for family in active_families(input) {
            if let Some(signals) = test.signals.get(&family) {
                for element in signals {
                    *selected_providers
                        .get_mut(&(family, element))
                        .expect("selected signal must have a provider count") -= 1;
                }
            }
        }
        selected.remove(index);
    }
}

fn union_for(input: &OptimizationInput, selected: &[TestKey]) -> SignalSet {
    let mut union = zeroed_like(&input.universe);

    for key in selected {
        let test = input
            .tests
            .iter()
            .find(|candidate| candidate.key == *key)
            .expect("selected key must exist in the input catalog");

        for family in active_families(input) {
            if let Some(signals) = test.signals.get(&family) {
                let entry = union.entry(family).or_default();
                *entry |= signals;
            }
        }
    }

    union
}

fn subtract_sets(left: &SignalSet, right: &SignalSet) -> SignalSet {
    left.iter()
        .map(|(family, signals)| {
            let covered = right.get(family).cloned().unwrap_or_default();
            (*family, signals - &covered)
        })
        .collect()
}

fn zeroed_like(universe: &SignalSet) -> SignalSet {
    universe
        .keys()
        .copied()
        .map(|family| (family, RoaringBitmap::new()))
        .collect()
}

fn is_empty_signal_set(signals: &SignalSet) -> bool {
    signals.values().all(RoaringBitmap::is_empty)
}

fn active_families(input: &OptimizationInput) -> Vec<SignalFamily> {
    active_families_from(&input.universe)
}

fn active_families_from(universe: &SignalSet) -> Vec<SignalFamily> {
    universe.keys().copied().collect()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use proptest::prelude::*;
    use roaring::RoaringBitmap;

    use super::*;
    use crate::model::{BuildPlatform, SignalFamily, TestKey};

    #[test]
    fn exact_prefers_the_cheapest_coverage_union() {
        let input = fixture(&[
            test("a", 10, 2, &[0, 1]),
            test("b", 50, 1, &[0, 1, 2]),
            test("c", 5, 3, &[2, 3]),
        ]);

        let result = build_exact(&input).unwrap();

        assert_eq!(result.selected_keys(), vec!["a", "c"]);
        assert_eq!(result.covered_regions, bitmap(&[0, 1, 2, 3]));
    }

    #[test]
    fn sole_provider_is_mandatory() {
        let input = fixture(&[test("a", 10, 1, &[0]), test("b", 1, 1, &[0, 1])]);

        assert_eq!(find_mandatory(&input), btreeset([key("b")]));
    }

    #[test]
    fn repeated_rows_with_the_same_key_are_one_distinct_provider() {
        let repeated = test("same", 1, 1, &[0]);
        let input = fixture(&[repeated.clone(), repeated]);

        assert_eq!(find_mandatory(&input), btreeset([key("same")]));
    }

    #[test]
    fn reverse_deletion_never_removes_a_sole_provider() {
        let input = fixture(&[
            test("cheap", 1, 1, &[0]),
            test("bridge", 1, 1, &[0, 1]),
            test("tail", 1, 1, &[1, 2]),
            test("sole", 20, 1, &[3]),
            test("helper", 1, 1, &[2]),
        ]);

        let result = build_exact(&input).unwrap();

        assert!(result.selected.contains(&key("sole")));
    }

    #[test]
    fn cheaper_superset_dominates_a_slower_subset() {
        let input = fixture(&[test("fast", 5, 2, &[0, 1]), test("slow", 8, 1, &[0])]);

        assert_eq!(
            find_dominated(&input),
            BTreeMap::from([(key("slow"), key("fast"))])
        );
    }

    #[test]
    fn higher_stability_duplicate_wins_even_if_its_key_is_later() {
        let input = fixture(&[
            test("alpha", 5, 1, &[0, 1]),
            test("zeta", 5, 9, &[0, 1]),
            test("tail", 1, 1, &[2]),
        ]);

        let result = build_exact(&input).unwrap();

        assert_eq!(result.selected_keys(), vec!["tail", "zeta"]);
    }

    #[test]
    fn equal_shape_dominance_matches_the_general_algorithm() {
        let input = fixture(&[
            test("preferred", 3, 4, &[0, 1]),
            test("duplicate", 3, 1, &[0, 1]),
            test("unrelated", 1, 5, &[2, 3]),
        ]);

        assert!(has_equal_signal_shape(&input));
        assert_eq!(find_dominated(&input), find_dominated_general(&input));
        assert_eq!(
            find_dominated(&input),
            BTreeMap::from([(key("duplicate"), key("preferred"))])
        );
    }

    #[test]
    fn equal_shape_dominance_ignores_inactive_signal_families() {
        let mut preferred = test("preferred", 2, 4, &[0, 1]);
        preferred
            .signals
            .insert(SignalFamily::Branches, bitmap(&[10]));
        let mut duplicate = test("duplicate", 3, 1, &[0, 1]);
        duplicate
            .signals
            .insert(SignalFamily::Branches, bitmap(&[20]));
        let mut input = fixture(&[preferred, duplicate, test("unrelated", 1, 5, &[2, 3])]);
        input.universe.remove(&SignalFamily::Branches);

        assert!(has_equal_signal_shape(&input));
        assert_eq!(find_dominated(&input), find_dominated_general(&input));
    }

    #[test]
    fn exact_selection_is_deterministic_for_cloned_input() {
        let input = fixture(&[
            test("alpha", 5, 1, &[0, 2]),
            test("beta", 5, 3, &[1, 3]),
            test("gamma", 10, 2, &[0, 1, 2, 3]),
        ]);

        let first = build_exact(&input).unwrap();
        let second = build_exact(&input.clone()).unwrap();

        assert_eq!(first.selected, second.selected);
        assert_eq!(first.covered, second.covered);
    }

    proptest! {
        #[test]
        fn exact_union_matches_input(rows in generated_rows()) {
            let input = input_from_rows(rows);
            let result = build_exact(&input).unwrap();

            prop_assert_eq!(union_for(&input, &result.selected), input.universe);
        }

        #[test]
        fn optimized_exact_matches_the_eager_reference(rows in generated_rows()) {
            let input = input_from_rows(rows);

            let optimized = build_exact(&input).unwrap();
            let eager = eager_reference(&input).unwrap();

            prop_assert_eq!(optimized.selected, eager.selected);
            prop_assert_eq!(optimized.selection_order, eager.selection_order);
            prop_assert_eq!(optimized.covered, eager.covered);
            prop_assert_eq!(optimized.estimated_work_ms, eager.estimated_work_ms);
        }
    }

    fn eager_reference(input: &OptimizationInput) -> Result<ExactResult, OptimizeError> {
        validate_input(input)?;
        let mandatory = find_mandatory(input);
        let dominated = find_dominated_general(input);
        let mut selected = input
            .tests
            .iter()
            .filter(|test| mandatory.contains(&test.key))
            .map(|test| test.key.clone())
            .collect::<Vec<_>>();
        selected.sort();
        let mut covered = union_for(input, &selected);
        let mut uncovered = subtract_sets(&input.universe, &covered);

        while !is_empty_signal_set(&uncovered) {
            let next = input
                .tests
                .iter()
                .filter(|test| !selected.contains(&test.key))
                .filter(|test| !dominated.contains_key(&test.key))
                .filter_map(|test| {
                    let score = marginal_score(test, &uncovered, &input.universe);
                    (score > 0.0).then_some((test, score))
                })
                .max_by(|(left, left_score), (right, right_score)| {
                    left_score
                        .total_cmp(right_score)
                        .then_with(|| crate::optimize::preferred_test_order(right, left))
                })
                .map(|(test, _)| test)
                .ok_or(OptimizeError::IncompleteCoverage)?;
            selected.push(next.key.clone());
            covered = union_for(input, &selected);
            uncovered = subtract_sets(&input.universe, &covered);
        }

        let mut index = selected.len();
        while index > 0 {
            index -= 1;
            if mandatory.contains(&selected[index]) {
                continue;
            }
            let candidate = selected.remove(index);
            if union_for(input, &selected) != input.universe {
                selected.insert(index, candidate);
            }
        }
        let selection_order = selected.clone();
        selected.sort();
        covered = union_for(input, &selected);

        Ok(ExactResult {
            selection_order,
            covered_regions: covered
                .get(&SignalFamily::Regions)
                .cloned()
                .unwrap_or_default(),
            estimated_work_ms: selected
                .iter()
                .map(|key| find_test_by_key(input, key).cost_ms.max(1))
                .sum(),
            selected,
            covered,
        })
    }

    fn find_test_by_key<'a>(input: &'a OptimizationInput, key: &TestKey) -> &'a OptimizationTest {
        input.tests.iter().find(|test| test.key == *key).unwrap()
    }

    fn fixture(rows: &[OptimizationTest]) -> OptimizationInput {
        let tests = rows.to_vec();
        let universe = tests.iter().fold(BTreeMap::new(), |mut acc, test| {
            for (family, signals) in &test.signals {
                let entry = acc.entry(*family).or_insert_with(RoaringBitmap::new);
                *entry |= signals;
            }
            acc
        });

        OptimizationInput { tests, universe }
    }

    fn input_from_rows(rows: Vec<RowFixture>) -> OptimizationInput {
        let tests = rows
            .into_iter()
            .enumerate()
            .map(|(index, row)| {
                let mut signals = BTreeMap::from([(SignalFamily::Regions, bitmap(&row.regions))]);

                if !row.branches.is_empty() {
                    signals.insert(SignalFamily::Branches, bitmap(&row.branches));
                }

                OptimizationTest {
                    key: key(&format!("test-{index}")),
                    cost_ms: row.cost_ms,
                    stability_samples: row.stability_samples,
                    mutation_quality: None,
                    signals,
                }
            })
            .collect::<Vec<_>>();

        let universe = tests.iter().fold(BTreeMap::new(), |mut acc, test| {
            for (family, signals) in &test.signals {
                let entry = acc.entry(*family).or_insert_with(RoaringBitmap::new);
                *entry |= signals;
            }
            acc
        });

        OptimizationInput { tests, universe }
    }

    fn test(name: &str, cost_ms: u64, stability_samples: u32, regions: &[u32]) -> OptimizationTest {
        OptimizationTest {
            key: key(name),
            cost_ms,
            stability_samples,
            mutation_quality: None,
            signals: BTreeMap::from([(SignalFamily::Regions, bitmap(regions))]),
        }
    }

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

    fn btreeset<const N: usize>(values: [TestKey; N]) -> BTreeSet<TestKey> {
        values.into_iter().collect()
    }

    fn generated_rows() -> impl Strategy<Value = Vec<RowFixture>> {
        prop::collection::vec(row_fixture(), 1..8)
    }

    fn row_fixture() -> impl Strategy<Value = RowFixture> {
        (
            1_u64..50,
            0_u32..5,
            prop::collection::vec(0_u32..12, 1..6),
            prop::collection::vec(0_u32..8, 0..4),
        )
            .prop_map(|(cost_ms, stability_samples, mut regions, mut branches)| {
                regions.sort_unstable();
                regions.dedup();
                branches.sort_unstable();
                branches.dedup();

                RowFixture {
                    cost_ms,
                    stability_samples,
                    regions,
                    branches,
                }
            })
    }

    #[derive(Clone, Debug)]
    struct RowFixture {
        cost_ms: u64,
        stability_samples: u32,
        regions: Vec<u32>,
        branches: Vec<u32>,
    }
}
