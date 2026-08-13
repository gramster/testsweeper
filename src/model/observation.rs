use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct TestKey {
    pub package_id: String,
    pub target_kind: String,
    pub target_name: String,
    pub binary_id: String,
    pub name: String,
    pub build_platform: BuildPlatform,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildPlatform {
    Host,
    Target,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Passed,
    Failed,
    TimedOut,
    Skipped,
    Interrupted,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignalFamily {
    Regions,
    Branches,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TestObservation {
    pub key: TestKey,
    pub outcome: Outcome,
    pub duration_ms: u64,
    pub instrumented_duration_ms: Option<u64>,
    pub signals: BTreeMap<SignalFamily, Vec<u32>>,
}

impl TestObservation {
    pub fn compressed_signals(&self) -> BTreeMap<SignalFamily, RoaringBitmap> {
        self.signals
            .iter()
            .map(|(family, elements)| (*family, elements.iter().copied().collect()))
            .collect()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TimingStats {
    pub samples: u32,
    pub median_ms: u64,
    pub median_absolute_deviation_ms: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SignalElementDescriptor {
    pub family: SignalFamily,
    pub canonical_key: String,
    pub display: BTreeMap<String, String>,
}
