mod confidence;
mod exact;

use std::collections::BTreeMap;

use thiserror::Error;

use crate::model::{
    BasisPoints, ParetoPoint, Portfolio, PortfolioEvidence, PortfolioName, SelectionEvidence,
    SignalFamily, TestKey,
};

pub use confidence::{build_threshold, pareto_frontier, required_count};
pub use exact::{
    ExactResult, OptimizationInput, OptimizationTest, SignalSet, build_exact, find_dominated,
    find_mandatory, unique_element_providers,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OptimizationResult {
    pub exact: Portfolio,
    pub p99: Portfolio,
    pub p95: Portfolio,
    pub p90: Portfolio,
    pub pareto: Vec<ParetoPoint>,
}

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum OptimizeError {
    #[error("optimizer input must contain at least one test")]
    EmptyCatalog,
    #[error("optimizer input must contain at least one observable signal")]
    EmptyUniverse,
    #[error("no exact portfolio preserves the full observed union")]
    IncompleteCoverage,
    #[error("optimizer confidence target {0} is unsupported")]
    UnsupportedPortfolioTarget(u16),
}

pub fn optimize(input: &OptimizationInput) -> Result<OptimizationResult, OptimizeError> {
    let exact = build_exact_portfolio(input)?;
    let p99 = build_threshold(
        input,
        BasisPoints::new(9_900).expect("known valid confidence"),
    )?;
    let p95 = build_threshold(
        input,
        BasisPoints::new(9_500).expect("known valid confidence"),
    )?;
    let p90 = build_threshold(
        input,
        BasisPoints::new(9_000).expect("known valid confidence"),
    )?;
    let pareto = pareto_frontier(input)?;

    Ok(OptimizationResult {
        exact,
        p99,
        p95,
        p90,
        pareto,
    })
}

fn build_exact_portfolio(input: &OptimizationInput) -> Result<Portfolio, OptimizeError> {
    let exact = build_exact(input)?;
    let unique_providers = unique_element_providers(input);
    let mandatory = unique_providers
        .values()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    let unique_provider_summaries = summarize_unique_providers(&unique_providers);
    let dominated = find_dominated(input);
    let observable = count_signal_set(&input.universe);

    let selected = exact.selected.clone();
    let selection_order = exact.selection_order.clone();

    let mut evidence = Vec::new();
    let mut running = zeroed_like(&input.universe);

    for key in &selection_order {
        let test = find_test(input, key);
        if mandatory.contains(key) {
            running = union_sets(&running, &test.signals);
            let (family, element_count) = unique_provider_summary(&unique_provider_summaries, key)
                .unwrap_or((
                    SignalFamily::Regions,
                    count_signal_set(&test.signals).into_values().sum(),
                ));
            evidence.push(PortfolioEvidence {
                key: key.clone(),
                evidence: SelectionEvidence::Mandatory {
                    family,
                    element_count,
                },
            });
        } else {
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
    }

    let selected_set = selected
        .iter()
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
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

    Ok(Portfolio {
        name: PortfolioName::Exact,
        selected,
        estimated_work_ms: exact.estimated_work_ms,
        covered: count_signal_set(&exact.covered),
        observable,
        verified: false,
        evidence,
    })
}

/// Groups a precomputed `unique_element_providers` map by (provider, family)
/// into per-family unique-element counts, so `unique_provider_summary` can
/// look a test up directly instead of rescanning every other test's signals.
fn summarize_unique_providers(
    unique_providers: &BTreeMap<(SignalFamily, u32), TestKey>,
) -> BTreeMap<TestKey, BTreeMap<SignalFamily, u64>> {
    let mut summaries = BTreeMap::<TestKey, BTreeMap<SignalFamily, u64>>::new();
    for ((family, _element), provider) in unique_providers {
        *summaries
            .entry(provider.clone())
            .or_default()
            .entry(*family)
            .or_insert(0) += 1;
    }
    summaries
}

fn unique_provider_summary(
    summaries: &BTreeMap<TestKey, BTreeMap<SignalFamily, u64>>,
    key: &TestKey,
) -> Option<(SignalFamily, u64)> {
    summaries
        .get(key)?
        .iter()
        .map(|(family, count)| (*family, *count))
        .max_by(|left, right| left.1.cmp(&right.1).then_with(|| left.0.cmp(&right.0)))
}

fn count_signal_set(signals: &SignalSet) -> std::collections::BTreeMap<SignalFamily, u64> {
    signals
        .iter()
        .map(|(family, bitmap)| (*family, bitmap.len()))
        .collect()
}

fn marginal_counts(test: &OptimizationTest, covered: &SignalSet) -> SignalSet {
    test.signals
        .iter()
        .map(|(family, signals)| {
            let existing = covered.get(family).cloned().unwrap_or_default();
            (*family, signals - &existing)
        })
        .collect()
}

fn union_sets(left: &SignalSet, right: &SignalSet) -> SignalSet {
    let mut union = left.clone();
    for (family, signals) in right {
        let entry = union.entry(*family).or_default();
        *entry |= signals;
    }
    union
}

fn zeroed_like(universe: &SignalSet) -> SignalSet {
    universe
        .keys()
        .copied()
        .map(|family| (family, roaring::RoaringBitmap::new()))
        .collect()
}

fn find_test<'a>(input: &'a OptimizationInput, key: &TestKey) -> &'a OptimizationTest {
    input
        .tests
        .iter()
        .find(|test| test.key == *key)
        .expect("selected key must exist in optimizer input")
}

fn preferred_test_order(left: &OptimizationTest, right: &OptimizationTest) -> std::cmp::Ordering {
    left.cost_ms
        .cmp(&right.cost_ms)
        .then_with(|| right.stability_samples.cmp(&left.stability_samples))
        .then_with(|| left.key.cmp(&right.key))
}
