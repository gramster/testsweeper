use std::collections::BTreeSet;

use crate::model::TestKey;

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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use roaring::RoaringBitmap;

    use crate::model::{BuildPlatform, SignalFamily, TestKey};
    use crate::optimize::{OptimizationInput, OptimizationTest};

    use super::ambiguous_middle;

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
            test("sole_provider", &[0, 1, 3]),   // mandatory: sole provider of region 0
            test("overlap_a", &[1, 2]),         // ambiguous middle: regions 1,2 shared with other tests
            test("overlap_b", &[2, 3]),         // ambiguous middle: regions 2,3 shared with other tests
            test("strict_subset", &[2]),        // dominated: strict subset of both overlap_a and overlap_b
        ];
        let universe = BTreeMap::from([(SignalFamily::Regions, bitmap(&[0, 1, 2, 3]))]);
        let input = OptimizationInput { tests, universe };

        let bucket = ambiguous_middle(&input);

        assert_eq!(
            bucket.tests,
            std::collections::BTreeSet::from([key("overlap_a"), key("overlap_b")])
        );
    }
}
