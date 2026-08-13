use serde::{Deserialize, Serialize};

use super::TestObservation;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CampaignId(pub String);

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CampaignFingerprint(pub String);

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignPhase {
    Doctor,
    Discover,
    Baseline,
    Instrument,
    Observe,
    Optimize,
    Validate,
    Render,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CampaignStatus {
    InProgress,
    Complete,
    Incomplete,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Campaign {
    pub id: CampaignId,
    pub fingerprint: CampaignFingerprint,
    pub phase: CampaignPhase,
    pub status: CampaignStatus,
    pub observations: Vec<TestObservation>,
}
