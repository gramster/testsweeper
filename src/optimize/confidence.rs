use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use roaring::RoaringBitmap;

use crate::model::{
    BasisPoints, ParetoPoint, Portfolio, PortfolioEvidence, PortfolioName, SelectionEvidence,
    SignalFamily, TestKey,
};

use super::{
    OptimizationInput, OptimizationTest, OptimizeError, SignalSet, count_signal_set,
    find_dominated, find_test, marginal_counts, union_sets, zeroed_like,
};

pub fn required_count(universe: u64, target: BasisPoints) -> u64 {
    universe
        .saturating_mul(u64::from(target.get()))
        .div_ceil(10_000)
}

pub fn build_threshold(
    input: &OptimizationInput,
    target: BasisPoints,
) -> Result<Portfolio, OptimizeError> {
    validate_input(input)?;
    let name = supported_portfolio_name(target)?;

    let dominated = find_dominated(input);
    let required = required_counts(&input.universe, target);
    let selected = greedy_select(input, &required, &dominated)?;
    let observable = count_signal_set(&input.universe);
    let covered = count_signal_set(&union_for_selected(input, &selected));
    let evidence = build_evidence(input, &selected, &dominated);

    Ok(Portfolio {
        name,
        estimated_work_ms: estimated_work_ms(input, &selected),
        selected,
        covered,
        observable,
        verified: false,
        evidence,
    })
}

pub fn pareto_frontier(input: &OptimizationInput) -> Result<Vec<ParetoPoint>, OptimizeError> {
    validate_input(input)?;

    let dominated = find_dominated(input);
    let order = greedy_order(input, &dominated)?;
    let mut candidates = Vec::new();
    let mut selected = Vec::new();
    let mut covered = zeroed_like(&input.universe);
    let mut estimated_work_ms = 0_u64;

    for key in order {
        let test = find_test(input, &key);
        selected.push(key);
        covered = union_sets(&covered, &test.signals);
        estimated_work_ms += test.cost_ms.max(1);
        candidates.push(ParetoPoint {
            selected: selected.clone(),
            estimated_work_ms,
            covered: count_signal_set(&covered),
            observable: count_signal_set(&input.universe),
        });
    }

    candidates.sort_by(preferred_point_order);
    candidates.dedup_by(|left, right| {
        left.selected == right.selected
            && left.estimated_work_ms == right.estimated_work_ms
            && left.covered == right.covered
            && left.observable == right.observable
    });

    let kept = non_dominated_indices(&candidates);
    Ok(candidates
        .into_iter()
        .enumerate()
        .filter(|(index, _)| kept.contains(index))
        .map(|(_, point)| point)
        .collect())
}

/// Returns the indices of `points` that no other point dominates, without
/// comparing every point against every other point in the common case.
///
/// Processing points cost-ascending (ties broken by total coverage
/// descending) guarantees any point capable of dominating a given point is
/// processed first: `point_dominates` requires the dominator's cost to be
/// no greater, and among equal-cost points a dominator's coverage sum is
/// always strictly greater. So each point only needs to be checked against
/// points already kept, never later ones.
///
/// A dominator must also have coverage >= the candidate in every family,
/// including a chosen `primary_family`. The kept frontier is maintained
/// sorted by primary-family coverage ascending, so `partition_point` finds
/// the (usually empty or tiny) suffix of already-kept points whose
/// primary-family coverage is high enough to even be a candidate dominator,
/// instead of scanning the whole frontier. For the caller's actual greedy
/// prefixes, coverage in every family is non-decreasing along the whole
/// candidate sequence, so that suffix is empty for essentially every point
/// and this runs in close to linear time; pathological inputs where many
/// points tie in the primary family fall back to scanning that tied group.
fn non_dominated_indices(points: &[ParetoPoint]) -> BTreeSet<usize> {
    let Some(primary_family) = points
        .first()
        .and_then(|point| point.observable.keys().next().copied())
    else {
        return BTreeSet::new();
    };
    let primary_value = |index: usize| -> u64 {
        points[index]
            .covered
            .get(&primary_family)
            .copied()
            .unwrap_or(0)
    };

    let mut order = (0..points.len()).collect::<Vec<_>>();
    order.sort_by(|&left, &right| {
        points[left]
            .estimated_work_ms
            .cmp(&points[right].estimated_work_ms)
            .then_with(|| total_coverage(&points[right]).cmp(&total_coverage(&points[left])))
    });

    let mut frontier = Vec::<usize>::new();
    let mut kept = BTreeSet::new();
    for index in order {
        let value = primary_value(index);
        let search_from = frontier.partition_point(|&kept_index| primary_value(kept_index) < value);
        let dominated = frontier[search_from..]
            .iter()
            .any(|&kept_index| point_dominates(&points[kept_index], &points[index]));
        if !dominated {
            let insert_at =
                frontier.partition_point(|&kept_index| primary_value(kept_index) <= value);
            frontier.insert(insert_at, index);
            kept.insert(index);
        }
    }
    kept
}

fn total_coverage(point: &ParetoPoint) -> u64 {
    point.covered.values().sum()
}

fn validate_input(input: &OptimizationInput) -> Result<(), OptimizeError> {
    if input.tests.is_empty() {
        return Err(OptimizeError::EmptyCatalog);
    }

    if input.universe.values().all(RoaringBitmap::is_empty) {
        return Err(OptimizeError::EmptyUniverse);
    }

    Ok(())
}

fn required_counts(universe: &SignalSet, target: BasisPoints) -> BTreeMap<SignalFamily, u64> {
    universe
        .iter()
        .map(|(family, signals)| (*family, required_count(signals.len(), target)))
        .collect()
}

fn greedy_select(
    input: &OptimizationInput,
    required: &BTreeMap<SignalFamily, u64>,
    dominated: &BTreeMap<TestKey, TestKey>,
) -> Result<Vec<TestKey>, OptimizeError> {
    let mut selected = greedy_order_until(input, dominated, |covered| {
        meets_required(covered, required)
    })?;
    reverse_delete(input, &mut selected, |covered| {
        meets_required(covered, required)
    });
    Ok(selected)
}

fn greedy_order(
    input: &OptimizationInput,
    dominated: &BTreeMap<TestKey, TestKey>,
) -> Result<Vec<TestKey>, OptimizeError> {
    greedy_order_until(input, dominated, |covered| covered == &input.universe)
}

fn greedy_order_until<F>(
    input: &OptimizationInput,
    dominated: &BTreeMap<TestKey, TestKey>,
    done: F,
) -> Result<Vec<TestKey>, OptimizeError>
where
    F: Fn(&SignalSet) -> bool,
{
    let mut selected = Vec::new();
    let mut selected_set = BTreeSet::new();
    let mut covered = zeroed_like(&input.universe);
    let preference_ranks = preference_ranks(input);
    let mut candidates = input
        .tests
        .iter()
        .enumerate()
        .filter(|(_, test)| !dominated.contains_key(&test.key))
        .filter_map(|(index, test)| {
            let score = marginal_score(test, &covered, &input.universe);
            (score > 0.0).then_some(ScoredTest {
                index,
                score,
                preference_rank: preference_ranks[index],
                revision: 0,
            })
        })
        .collect::<BinaryHeap<_>>();
    let mut revision = 0;

    while !done(&covered) {
        let Some(mut candidate) = candidates.pop() else {
            return Err(OptimizeError::IncompleteCoverage);
        };
        let next = &input.tests[candidate.index];
        if selected_set.contains(&next.key) {
            continue;
        }
        if candidate.revision != revision {
            candidate.score = marginal_score(next, &covered, &input.universe);
            candidate.revision = revision;
            if candidate.score > 0.0 {
                candidates.push(candidate);
            }
            continue;
        }

        selected.push(next.key.clone());
        selected_set.insert(next.key.clone());
        for (family, signals) in &next.signals {
            *covered.entry(*family).or_default() |= signals;
        }
        revision += 1;
    }

    Ok(selected)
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
        preferred_test_order(&input.tests[*left], &input.tests[*right])
            .then_with(|| right.cmp(left))
    });
    let mut ranks = vec![0; input.tests.len()];
    for (rank, index) in preferred.into_iter().enumerate() {
        ranks[index] = rank;
    }
    ranks
}

fn marginal_score(test: &OptimizationTest, covered: &SignalSet, universe: &SignalSet) -> f64 {
    let utility = universe
        .iter()
        .map(|(family, full)| {
            let gained = test.signals.get(family).map_or(0, |signals| {
                signals.len()
                    - covered
                        .get(family)
                        .map_or(0, |existing| signals.intersection_len(existing))
            }) as f64;
            gained / full.len().max(1) as f64
        })
        .sum::<f64>();
    utility / test.cost_ms.max(1) as f64
}

fn reverse_delete<F>(input: &OptimizationInput, selected: &mut Vec<TestKey>, keeps: F)
where
    F: Fn(&SignalSet) -> bool,
{
    let mut index = selected.len();
    while index > 0 {
        index -= 1;
        let candidate = selected.remove(index);
        let remaining = union_for_selected(input, selected);
        if !keeps(&remaining) {
            selected.insert(index, candidate);
        }
    }
}

fn build_evidence(
    input: &OptimizationInput,
    selected: &[TestKey],
    dominated: &BTreeMap<TestKey, TestKey>,
) -> Vec<PortfolioEvidence> {
    let mut evidence = Vec::new();
    let mut running = zeroed_like(&input.universe);
    let selected_set = selected.iter().cloned().collect::<BTreeSet<_>>();

    for key in selected {
        let test = find_test(input, key);
        let new_elements = marginal_counts(test, &running);
        running = union_sets(&running, &test.signals);
        evidence.push(PortfolioEvidence {
            key: key.clone(),
            evidence: SelectionEvidence::Marginal {
                new_elements: count_signal_set(&new_elements),
                cost_ms: test.cost_ms,
            },
        });
    }

    let mut unselected = input
        .tests
        .iter()
        .filter(|test| !selected_set.contains(&test.key))
        .collect::<Vec<_>>();
    unselected.sort_by(|left, right| preferred_test_order(left, right));

    for test in unselected {
        let evidence_kind = dominated
            .get(&test.key)
            .cloned()
            .map(|by| SelectionEvidence::Dominated { by })
            .unwrap_or(SelectionEvidence::Complete);
        evidence.push(PortfolioEvidence {
            key: test.key.clone(),
            evidence: evidence_kind,
        });
    }

    evidence
}

fn preferred_test_order(left: &OptimizationTest, right: &OptimizationTest) -> Ordering {
    left.cost_ms
        .cmp(&right.cost_ms)
        .then_with(|| right.stability_samples.cmp(&left.stability_samples))
        .then_with(|| left.key.cmp(&right.key))
}

fn meets_required(covered: &SignalSet, required: &BTreeMap<SignalFamily, u64>) -> bool {
    required.iter().all(|(family, count)| {
        covered
            .get(family)
            .map(|signals| signals.len())
            .unwrap_or(0)
            >= *count
    })
}

fn union_for_selected(input: &OptimizationInput, selected: &[TestKey]) -> SignalSet {
    let mut union = zeroed_like(&input.universe);
    for key in selected {
        union = union_sets(&union, &find_test(input, key).signals);
    }
    union
}

fn estimated_work_ms(input: &OptimizationInput, selected: &[TestKey]) -> u64 {
    selected
        .iter()
        .map(|key| find_test(input, key).cost_ms.max(1))
        .sum()
}

fn supported_portfolio_name(target: BasisPoints) -> Result<PortfolioName, OptimizeError> {
    match target.get() {
        9_900 => Ok(PortfolioName::P99),
        9_500 => Ok(PortfolioName::P95),
        9_000 => Ok(PortfolioName::P90),
        value => Err(OptimizeError::UnsupportedPortfolioTarget(value)),
    }
}

fn preferred_point_order(left: &ParetoPoint, right: &ParetoPoint) -> Ordering {
    left.estimated_work_ms
        .cmp(&right.estimated_work_ms)
        .then_with(|| left.selected.len().cmp(&right.selected.len()))
        .then_with(|| left.selected.cmp(&right.selected))
}

fn point_dominates(left: &ParetoPoint, right: &ParetoPoint) -> bool {
    if left.estimated_work_ms > right.estimated_work_ms {
        return false;
    }

    let mut strict = left.estimated_work_ms < right.estimated_work_ms;
    let families = left
        .observable
        .keys()
        .chain(right.observable.keys())
        .copied()
        .collect::<BTreeSet<_>>();

    for family in families {
        let left_covered = left.covered.get(&family).copied().unwrap_or(0);
        let right_covered = right.covered.get(&family).copied().unwrap_or(0);
        if left_covered < right_covered {
            return false;
        }
        strict |= left_covered > right_covered;
    }

    strict
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use roaring::RoaringBitmap;

    use super::{build_threshold, pareto_frontier, required_count};
    use crate::model::{BasisPoints, BuildPlatform, SelectionEvidence, SignalFamily, TestKey};
    use crate::optimize::{OptimizationInput, OptimizationTest, optimize};

    #[test]
    fn threshold_is_met_independently_for_each_family() {
        let input = two_family_fixture();

        let result = build_threshold(&input, BasisPoints::new(9_000).unwrap()).unwrap();

        assert!(result.coverage_ratio(SignalFamily::Regions).unwrap() >= 0.90);
        assert!(result.coverage_ratio(SignalFamily::Branches).unwrap() >= 0.90);
    }

    #[test]
    fn threshold_rounds_up_to_an_integer_requirement() {
        assert_eq!(required_count(3, BasisPoints::new(9_000).unwrap()), 3);
        assert_eq!(required_count(101, BasisPoints::new(9_900).unwrap()), 100);
    }

    #[test]
    fn confidence_selection_does_not_preselect_exact_only_provider() {
        let input = fixture(&[
            test(
                "cheap-a",
                5,
                3,
                &[0, 1, 2, 3, 4, 5, 6, 7, 8],
                &[10, 11, 12, 13],
            ),
            test("cheap-b", 5, 2, &[9], &[14, 15, 16, 17, 18]),
            test("expensive-exact", 100, 1, &[10], &[19]),
        ]);

        let result = build_threshold(&input, BasisPoints::new(9_000).unwrap()).unwrap();

        assert_eq!(result.selected_keys(), vec!["cheap-a", "cheap-b"]);
    }

    #[test]
    fn identical_inputs_produce_identical_evidence_ordering() {
        let input = fixture(&[
            test("alpha", 5, 3, &[0, 1], &[10]),
            test("beta", 5, 2, &[2], &[11, 12]),
            test("gamma", 8, 1, &[3], &[13]),
        ]);

        let first = optimize(&input).unwrap();
        let second = optimize(&input.clone()).unwrap();

        assert_eq!(first.p90.evidence, second.p90.evidence);
        assert_eq!(first.p95.evidence, second.p95.evidence);
        assert_eq!(first.p99.evidence, second.p99.evidence);
        assert_eq!(first.exact.evidence, second.exact.evidence);
    }

    #[test]
    fn dominated_curve_points_are_removed() {
        let dominator = crate::model::ParetoPoint {
            selected: vec![key("alpha"), key("gamma")],
            estimated_work_ms: 5,
            covered: BTreeMap::from([(SignalFamily::Regions, 5), (SignalFamily::Branches, 4)]),
            observable: BTreeMap::from([(SignalFamily::Regions, 5), (SignalFamily::Branches, 5)]),
        };
        let dominated = crate::model::ParetoPoint {
            selected: vec![key("alpha"), key("beta"), key("gamma")],
            estimated_work_ms: 7,
            covered: BTreeMap::from([(SignalFamily::Regions, 5), (SignalFamily::Branches, 4)]),
            observable: BTreeMap::from([(SignalFamily::Regions, 5), (SignalFamily::Branches, 5)]),
        };

        assert!(super::point_dominates(&dominator, &dominated));
    }

    #[test]
    fn non_dominated_indices_drops_dominated_points_including_same_cost_ties() {
        // Same cost as `cheap_dominator` but strictly less coverage: only
        // catchable if same-cost points are ordered so the dominator is
        // processed before the point it dominates.
        let cheap_dominated = crate::model::ParetoPoint {
            selected: vec![key("alpha")],
            estimated_work_ms: 5,
            covered: BTreeMap::from([(SignalFamily::Regions, 3)]),
            observable: BTreeMap::from([(SignalFamily::Regions, 10)]),
        };
        let cheap_dominator = crate::model::ParetoPoint {
            selected: vec![key("beta")],
            estimated_work_ms: 5,
            covered: BTreeMap::from([(SignalFamily::Regions, 5)]),
            observable: BTreeMap::from([(SignalFamily::Regions, 10)]),
        };
        // Higher cost but also higher coverage than either cheap point, so
        // nothing dominates it.
        let expensive_non_dominated = crate::model::ParetoPoint {
            selected: vec![key("gamma")],
            estimated_work_ms: 10,
            covered: BTreeMap::from([(SignalFamily::Regions, 8)]),
            observable: BTreeMap::from([(SignalFamily::Regions, 10)]),
        };

        let points = vec![cheap_dominated, cheap_dominator, expensive_non_dominated];

        let kept = super::non_dominated_indices(&points);

        assert_eq!(kept, BTreeSet::from([1, 2]));
    }

    #[test]
    fn pareto_frontier_contains_only_greedy_prefixes() {
        let input = fixture(&[
            test("alpha", 1, 3, &[0, 1, 2], &[10]),
            test("beta", 1, 2, &[3, 4], &[11]),
            test("gamma", 2, 1, &[3, 4], &[11, 12, 13, 14]),
        ]);

        let dominated = crate::optimize::find_dominated(&input);
        let greedy = super::greedy_order(&input, &dominated).unwrap();
        let prefixes = (1..=greedy.len())
            .map(|len| greedy.iter().take(len).cloned().collect::<Vec<_>>())
            .collect::<Vec<_>>();

        let frontier = pareto_frontier(&input).unwrap();

        assert!(
            frontier
                .iter()
                .all(|point| prefixes.iter().any(|prefix| prefix == &point.selected))
        );
    }

    #[test]
    fn lazy_greedy_order_matches_the_eager_reference() {
        let input = fixture(&[
            test("alpha", 2, 3, &[0, 1, 2], &[10]),
            test("beta", 2, 2, &[2, 3, 4], &[11, 12]),
            test("gamma", 1, 1, &[4, 5], &[12, 13]),
            test("delta", 4, 4, &[0, 5], &[10, 13, 14]),
        ]);
        let dominated = crate::optimize::find_dominated(&input);

        assert_eq!(
            super::greedy_order(&input, &dominated).unwrap(),
            eager_greedy_order(&input, &dominated).unwrap()
        );
    }

    #[test]
    fn build_threshold_rejects_unsupported_named_target() {
        let input = two_family_fixture();

        let error = build_threshold(&input, BasisPoints::new(8_000).unwrap()).unwrap_err();

        assert_eq!(
            error.to_string(),
            "optimizer confidence target 8000 is unsupported"
        );
    }

    #[test]
    fn marginal_evidence_is_recorded_for_selected_tests() {
        let input = two_family_fixture();

        let result = build_threshold(&input, BasisPoints::new(9_000).unwrap()).unwrap();

        assert!(matches!(
            result.evidence.first().map(|entry| &entry.evidence),
            Some(SelectionEvidence::Marginal { .. })
        ));
    }

    #[test]
    fn exact_evidence_counts_only_new_elements_after_mandatory_tests() {
        let input = fixture(&[
            test("mandatory", 2, 3, &[0, 2], &[10, 12]),
            test("bridge", 3, 2, &[0, 1], &[10, 11]),
            test("tail", 10, 1, &[1], &[11]),
        ]);

        let result = optimize(&input).unwrap();
        let bridge = result
            .exact
            .evidence
            .iter()
            .find(|entry| entry.key == key("bridge"))
            .unwrap();

        assert_eq!(
            bridge.evidence,
            SelectionEvidence::Marginal {
                new_elements: BTreeMap::from([
                    (SignalFamily::Regions, 1),
                    (SignalFamily::Branches, 1),
                ]),
                cost_ms: 3,
            }
        );
    }

    #[test]
    fn exact_unselected_evidence_is_sorted_by_preferred_test_order() {
        let input = fixture(&[
            test("cover-all", 1, 3, &[0, 1], &[10, 11]),
            test("slower", 5, 1, &[0], &[10]),
            test("faster", 2, 4, &[1], &[11]),
        ]);

        let result = optimize(&input).unwrap();
        let unselected = result
            .exact
            .evidence
            .iter()
            .filter(|entry| entry.key.name != "cover-all")
            .map(|entry| entry.key.name.as_str())
            .collect::<Vec<_>>();

        assert_eq!(unselected, vec!["faster", "slower"]);
    }

    fn two_family_fixture() -> OptimizationInput {
        fixture(&[
            test("alpha", 5, 2, &[0, 1], &[10]),
            test("beta", 5, 2, &[2], &[11, 12]),
            test("gamma", 5, 2, &[3], &[13]),
        ])
    }

    fn eager_greedy_order(
        input: &OptimizationInput,
        dominated: &BTreeMap<TestKey, TestKey>,
    ) -> Result<Vec<TestKey>, crate::optimize::OptimizeError> {
        let mut selected = Vec::new();
        let mut selected_set = BTreeSet::new();
        let mut covered = super::zeroed_like(&input.universe);

        while covered != input.universe {
            let next = input
                .tests
                .iter()
                .filter(|test| !selected_set.contains(&test.key))
                .filter(|test| !dominated.contains_key(&test.key))
                .filter_map(|test| {
                    let score = super::marginal_score(test, &covered, &input.universe);
                    (score > 0.0).then_some((test, score))
                })
                .max_by(|(left, left_score), (right, right_score)| {
                    left_score
                        .total_cmp(right_score)
                        .then_with(|| super::preferred_test_order(right, left))
                })
                .map(|(test, _)| test)
                .ok_or(crate::optimize::OptimizeError::IncompleteCoverage)?;
            selected.push(next.key.clone());
            selected_set.insert(next.key.clone());
            covered = super::union_sets(&covered, &next.signals);
        }
        Ok(selected)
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

    fn test(
        name: &str,
        cost_ms: u64,
        stability_samples: u32,
        regions: &[u32],
        branches: &[u32],
    ) -> OptimizationTest {
        let mut signals = BTreeMap::from([(SignalFamily::Regions, bitmap(regions))]);
        signals.insert(SignalFamily::Branches, bitmap(branches));

        OptimizationTest {
            key: key(name),
            cost_ms,
            stability_samples,
            signals,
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

    trait PortfolioNames {
        fn selected_keys(&self) -> Vec<String>;
    }

    impl PortfolioNames for crate::model::Portfolio {
        fn selected_keys(&self) -> Vec<String> {
            self.selected.iter().map(|key| key.name.clone()).collect()
        }
    }
}
