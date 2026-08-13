mod support {
    pub mod tracking_allocator;
}

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use roaring::RoaringBitmap;
use testsweeper::model::{BuildPlatform, SignalFamily, TestKey};
use testsweeper::optimize::{OptimizationInput, OptimizationTest, optimize};

use support::tracking_allocator;

#[global_allocator]
static ALLOCATOR: tracking_allocator::TrackingAllocator = tracking_allocator::TrackingAllocator;

#[test]
#[ignore = "release-mode CI acceptance budget"]
fn optimizer_meets_v1_scale_budget() {
    let input = deterministic_sparse_input(10_000, 250_000, 0.01, 0x5eed);
    tracking_allocator::reset_peak();
    let started = Instant::now();

    let result = optimize(&input).unwrap();

    let elapsed = started.elapsed();
    let peak_bytes = tracking_allocator::peak_bytes();
    eprintln!("optimizer elapsed={elapsed:?} peak_bytes={peak_bytes}");
    assert!(!result.exact.selected.is_empty());
    assert!(
        elapsed < Duration::from_secs(30),
        "optimizer took {elapsed:?}; budget is 30s"
    );
    assert!(
        peak_bytes < 1_073_741_824,
        "optimizer peaked at {peak_bytes} bytes; budget is 1 GiB"
    );
}

fn deterministic_sparse_input(
    test_count: usize,
    element_count: u32,
    density: f64,
    seed: u64,
) -> OptimizationInput {
    assert!(test_count > 0);
    assert!(element_count > 0);
    assert!((0.0..=1.0).contains(&density));

    let elements_per_test = (f64::from(element_count) * density).round() as u32;
    let universe = BTreeMap::from([(
        SignalFamily::Regions,
        (0..element_count).collect::<RoaringBitmap>(),
    )]);
    let tests = (0..test_count)
        .map(|index| {
            let start = mix(seed ^ index as u64) % u64::from(element_count);
            let step = coprime_step(mix(seed.wrapping_add(index as u64)), element_count);
            let regions = (0..elements_per_test)
                .map(|offset| {
                    ((start + u64::from(offset) * u64::from(step)) % u64::from(element_count))
                        as u32
                })
                .collect::<RoaringBitmap>();

            OptimizationTest {
                key: TestKey {
                    package_id: "synthetic 0.0.0".to_owned(),
                    target_kind: "test".to_owned(),
                    target_name: "scale".to_owned(),
                    binary_id: "scale".to_owned(),
                    name: format!("test_{index:05}"),
                    build_platform: BuildPlatform::Target,
                },
                cost_ms: 1 + mix(seed ^ (index as u64).rotate_left(17)) % 100,
                stability_samples: 3,
                mutation_quality: None,
                signals: BTreeMap::from([(SignalFamily::Regions, regions)]),
            }
        })
        .collect();

    OptimizationInput { tests, universe }
}

fn coprime_step(value: u64, modulus: u32) -> u32 {
    let mut candidate = (value % u64::from(modulus)) as u32 | 1;
    while greatest_common_divisor(candidate, modulus) != 1 {
        candidate = candidate.wrapping_add(2) % modulus;
        if candidate == 0 {
            candidate = 1;
        }
    }
    candidate
}

fn greatest_common_divisor(mut left: u32, mut right: u32) -> u32 {
    while right != 0 {
        (left, right) = (right, left % right);
    }
    left
}

fn mix(mut value: u64) -> u64 {
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}
