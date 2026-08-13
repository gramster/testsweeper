use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

use super::{Outcome, SignalFamily, TestKey};

#[derive(Clone, Debug, Error, Eq, PartialEq)]
pub enum ModelError {
    #[error("basis points must be between 0 and 10000, got {0}")]
    InvalidBasisPoints(u16),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct BasisPoints(u16);

impl BasisPoints {
    pub fn new(value: u16) -> Result<Self, ModelError> {
        (value <= 10_000)
            .then_some(Self(value))
            .ok_or(ModelError::InvalidBasisPoints(value))
    }

    pub fn get(self) -> u16 {
        self.0
    }
}

impl<'de> Deserialize<'de> for BasisPoints {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = u16::deserialize(deserializer)?;
        Self::new(value).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PortfolioName {
    Exact,
    P99,
    P95,
    P90,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SelectionEvidence {
    Mandatory {
        family: SignalFamily,
        element_count: u64,
    },
    Marginal {
        new_elements: BTreeMap<SignalFamily, u64>,
        cost_ms: u64,
    },
    Complete,
    Dominated {
        by: TestKey,
    },
    Ineligible {
        outcome: Outcome,
    },
    Unstable {
        samples: u32,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PortfolioEvidence {
    pub key: TestKey,
    pub evidence: SelectionEvidence,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Portfolio {
    pub name: PortfolioName,
    pub selected: Vec<TestKey>,
    pub estimated_work_ms: u64,
    pub covered: BTreeMap<SignalFamily, u64>,
    pub observable: BTreeMap<SignalFamily, u64>,
    pub verified: bool,
    pub evidence: Vec<PortfolioEvidence>,
}

impl Portfolio {
    pub fn coverage_ratio(&self, family: SignalFamily) -> Option<f64> {
        let observable = *self.observable.get(&family)?;
        let covered = *self.covered.get(&family).unwrap_or(&0);

        (observable != 0).then_some(covered as f64 / observable as f64)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ParetoPoint {
    pub selected: Vec<TestKey>,
    pub estimated_work_ms: u64,
    pub covered: BTreeMap<SignalFamily, u64>,
    pub observable: BTreeMap<SignalFamily, u64>,
}

impl ParetoPoint {
    pub fn coverage_ratio(&self, family: SignalFamily) -> Option<f64> {
        let observable = *self.observable.get(&family)?;
        let covered = *self.covered.get(&family).unwrap_or(&0);

        (observable != 0).then_some(covered as f64 / observable as f64)
    }
}
