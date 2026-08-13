use base64::{Engine as _, engine::general_purpose::STANDARD};
use roaring::RoaringBitmap;
use serde_json::json;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};
use testsweeper::artifact::{
    AnalysisArtifactV1, ArtifactEnvelope, ArtifactError, BitmapV1, CampaignPhaseV1,
    CampaignStatusV1, CampaignV1, DiagnosticV1, OutcomeV1, ParetoPointV1, PortfolioEvidenceV1,
    PortfolioNameV1, PortfolioV1, SelectionEvidenceV1, SignalElementV1, SignalFamilyV1,
    TestObservationV1, ValidationV1, from_slice, load_json, save_json, to_vec,
};
use testsweeper::model::{
    BuildPlatform, Campaign, CampaignFingerprint, CampaignId, CampaignPhase, CampaignStatus,
    Outcome, ParetoPoint, Portfolio, PortfolioEvidence, PortfolioName, SelectionEvidence,
    SignalFamily, TestKey, TestObservation,
};

#[test]
fn v1_artifact_round_trips_and_ignores_additive_fields() {
    let artifact = fixture_artifact();

    let bytes = to_vec(&artifact).unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["future_addition"] = json!({ "safe": true });
    value["analysis"]["future_signal"] = json!(["ignored"]);

    let decoded = from_slice(&serde_json::to_vec(&value).unwrap()).unwrap();

    assert_eq!(decoded.schema_major, 1);
    assert_eq!(decoded.schema_minor, 0);
    assert_eq!(decoded.analysis.campaign.id, artifact.analysis.campaign.id);
    assert_eq!(decoded.analysis.tests, artifact.analysis.tests);
}

#[test]
fn v1_artifact_rejects_unsupported_major_versions() {
    let artifact = fixture_artifact();
    let bytes = to_vec(&artifact).unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["schema_major"] = json!(2);

    let error = from_slice(&serde_json::to_vec(&value).unwrap()).unwrap_err();

    assert_eq!(error, ArtifactError::UnsupportedMajor(2));
}

#[test]
fn v1_fixture_is_byte_stable_and_newline_terminated() {
    let fixture = include_bytes!("fixtures/artifact-v1.json");

    let decoded = from_slice(fixture).unwrap();
    let encoded_once = to_vec(&decoded).unwrap();
    let encoded_twice = to_vec(&decoded).unwrap();

    assert_eq!(encoded_once, fixture);
    assert_eq!(encoded_once, encoded_twice);
    assert_eq!(encoded_once.last(), Some(&b'\n'));
}

#[test]
fn v1_artifact_saves_and_loads_json_files() {
    let artifact = fixture_artifact();
    let path = unique_temp_path("artifact-v1");

    save_json(&path, &artifact).unwrap();
    let loaded = load_json(&path).unwrap();

    assert_eq!(loaded, artifact);

    std::fs::remove_file(path).unwrap();
}

#[cfg(unix)]
#[test]
fn save_json_atomically_replaces_destination_without_following_symlinks() {
    use std::os::unix::fs::symlink;

    let artifact = fixture_artifact();
    let directory = tempfile::tempdir().unwrap();
    let protected = directory.path().join("protected.json");
    let destination = directory.path().join("artifact.json");
    std::fs::write(&protected, b"protected\n").unwrap();
    symlink(&protected, &destination).unwrap();

    save_json(&destination, &artifact).unwrap();

    assert_eq!(std::fs::read(&protected).unwrap(), b"protected\n");
    assert_eq!(load_json(&destination).unwrap(), artifact);
    assert!(
        !std::fs::symlink_metadata(&destination)
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[test]
fn analysis_artifact_from_models_compresses_signals_and_sorts_selected_tests() {
    let alpha = test_key("crate-a", "alpha");
    let beta = test_key("crate-a", "beta");
    let artifact = AnalysisArtifactV1::try_from_models(
        &Campaign {
            id: CampaignId("campaign-002".to_owned()),
            fingerprint: CampaignFingerprint("fingerprint-002".to_owned()),
            phase: CampaignPhase::Optimize,
            status: CampaignStatus::Complete,
            observations: vec![TestObservation {
                key: beta.clone(),
                outcome: Outcome::Passed,
                duration_ms: 18,
                instrumented_duration_ms: Some(28),
                signals: BTreeMap::from([
                    (SignalFamily::Regions, vec![3, 1, 3, 2]),
                    (SignalFamily::Branches, vec![11, 10, 11]),
                ]),
            }],
        },
        vec![signal_element(
            SignalFamily::Regions,
            1,
            "src/lib.rs:10:1-10:8",
            "region a",
        )],
        &[Portfolio {
            name: PortfolioName::Exact,
            selected: vec![beta.clone(), alpha.clone()],
            estimated_work_ms: 30,
            covered: BTreeMap::from([(SignalFamily::Regions, 3), (SignalFamily::Branches, 2)]),
            observable: BTreeMap::from([(SignalFamily::Regions, 3), (SignalFamily::Branches, 2)]),
            verified: true,
            evidence: vec![PortfolioEvidence {
                key: beta.clone(),
                evidence: SelectionEvidence::Complete,
            }],
        }],
        &[ParetoPoint {
            selected: vec![beta.clone(), alpha.clone()],
            estimated_work_ms: 30,
            covered: BTreeMap::from([(SignalFamily::Regions, 3), (SignalFamily::Branches, 2)]),
            observable: BTreeMap::from([(SignalFamily::Regions, 3), (SignalFamily::Branches, 2)]),
        }],
        None,
        vec![],
    )
    .unwrap();

    assert_eq!(
        artifact.tests[0]
            .signals
            .get(&SignalFamilyV1::Regions)
            .unwrap()
            .to_bitmap()
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(
        artifact.portfolios[0]
            .selected
            .iter()
            .map(|key| key.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"]
    );
    assert_eq!(
        artifact.pareto[0]
            .selected
            .iter()
            .map(|key| key.name.as_str())
            .collect::<Vec<_>>(),
        vec!["alpha", "beta"]
    );
}

#[test]
fn analysis_artifact_from_models_converts_portfolio_evidence_variants() {
    let alpha = test_key("crate-a", "alpha");
    let beta = test_key("crate-a", "beta");
    let gamma = test_key("crate-a", "gamma");
    let artifact = AnalysisArtifactV1::try_from_models(
        &Campaign {
            id: CampaignId("campaign-003".to_owned()),
            fingerprint: CampaignFingerprint("fingerprint-003".to_owned()),
            phase: CampaignPhase::Optimize,
            status: CampaignStatus::Complete,
            observations: vec![TestObservation {
                key: alpha.clone(),
                outcome: Outcome::Passed,
                duration_ms: 12,
                instrumented_duration_ms: Some(18),
                signals: BTreeMap::from([(SignalFamily::Regions, vec![1, 2])]),
            }],
        },
        vec![],
        &[Portfolio {
            name: PortfolioName::Exact,
            selected: vec![gamma.clone(), alpha.clone()],
            estimated_work_ms: 42,
            covered: BTreeMap::from([(SignalFamily::Regions, 2)]),
            observable: BTreeMap::from([(SignalFamily::Regions, 3)]),
            verified: true,
            evidence: vec![
                PortfolioEvidence {
                    key: alpha.clone(),
                    evidence: SelectionEvidence::Mandatory {
                        family: SignalFamily::Regions,
                        element_count: 2,
                    },
                },
                PortfolioEvidence {
                    key: beta.clone(),
                    evidence: SelectionEvidence::Marginal {
                        new_elements: BTreeMap::from([
                            (SignalFamily::Regions, 1),
                            (SignalFamily::Branches, 2),
                        ]),
                        cost_ms: 30,
                    },
                },
                PortfolioEvidence {
                    key: gamma.clone(),
                    evidence: SelectionEvidence::Dominated { by: alpha.clone() },
                },
                PortfolioEvidence {
                    key: test_key("crate-a", "delta"),
                    evidence: SelectionEvidence::Ineligible {
                        outcome: Outcome::Failed,
                    },
                },
                PortfolioEvidence {
                    key: test_key("crate-a", "epsilon"),
                    evidence: SelectionEvidence::Unstable { samples: 3 },
                },
                PortfolioEvidence {
                    key: test_key("crate-a", "zeta"),
                    evidence: SelectionEvidence::Complete,
                },
            ],
        }],
        &[],
        None,
        vec![],
    )
    .unwrap();

    assert_eq!(
        artifact.portfolios[0].evidence,
        vec![
            PortfolioEvidenceV1 {
                key: (&alpha).into(),
                evidence: SelectionEvidenceV1::Mandatory {
                    family: SignalFamilyV1::Regions,
                    element_count: 2,
                },
            },
            PortfolioEvidenceV1 {
                key: (&beta).into(),
                evidence: SelectionEvidenceV1::Marginal {
                    new_elements: BTreeMap::from([
                        (SignalFamilyV1::Regions, 1),
                        (SignalFamilyV1::Branches, 2),
                    ]),
                    cost_ms: 30,
                },
            },
            PortfolioEvidenceV1 {
                key: (&gamma).into(),
                evidence: SelectionEvidenceV1::Dominated {
                    by: (&alpha).into(),
                },
            },
            PortfolioEvidenceV1 {
                key: (&test_key("crate-a", "delta")).into(),
                evidence: SelectionEvidenceV1::Ineligible {
                    outcome: OutcomeV1::Failed,
                },
            },
            PortfolioEvidenceV1 {
                key: (&test_key("crate-a", "epsilon")).into(),
                evidence: SelectionEvidenceV1::Unstable { samples: 3 },
            },
            PortfolioEvidenceV1 {
                key: (&test_key("crate-a", "zeta")).into(),
                evidence: SelectionEvidenceV1::Complete,
            },
        ]
    );
}

#[test]
fn artifact_envelope_serde_rejects_invalid_schema_versions_for_writes() {
    let error = serde_json::to_vec(&ArtifactEnvelope {
        schema_major: 9,
        schema_minor: 3,
        analysis: fixture_artifact().analysis,
    })
    .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("unsupported artifact schema version 9.3")
    );
}

#[test]
fn from_slice_rejects_unsupported_bitmap_encodings() {
    let artifact = fixture_artifact();
    let bytes = to_vec(&artifact).unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["analysis"]["tests"][0]["signals"]["regions"]["encoding"] = json!("plain-text");

    let error = from_slice(&serde_json::to_vec(&value).unwrap()).unwrap_err();

    assert_eq!(
        error,
        ArtifactError::UnsupportedBitmapEncoding("plain-text".to_owned())
    );
}

#[test]
fn from_slice_rejects_invalid_bitmap_payloads() {
    let artifact = fixture_artifact();
    let bytes = to_vec(&artifact).unwrap();
    let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    value["analysis"]["tests"][0]["signals"]["regions"]["data"] = json!("%%%");

    let error = from_slice(&serde_json::to_vec(&value).unwrap()).unwrap_err();

    assert!(matches!(error, ArtifactError::Base64(_)), "{error:?}");
}

fn fixture_artifact() -> ArtifactEnvelope {
    ArtifactEnvelope::v1(AnalysisArtifactV1 {
        campaign: CampaignV1 {
            id: "campaign-001".to_owned(),
            fingerprint: "fingerprint-001".to_owned(),
            phase: CampaignPhaseV1::Render,
            status: CampaignStatusV1::Complete,
        },
        baseline_wall_time_ms: Some(36),
        tests: vec![
            TestObservationV1 {
                key: (&test_key("crate-a", "alpha")).into(),
                outcome: OutcomeV1::Passed,
                duration_ms: 12,
                instrumented_duration_ms: Some(20),
                signals: BTreeMap::from([
                    (SignalFamilyV1::Regions, bitmap(&[1, 2, 3])),
                    (SignalFamilyV1::Branches, bitmap(&[10, 11])),
                ]),
                mutation_quality: None,
            },
            TestObservationV1 {
                key: (&test_key("crate-a", "beta")).into(),
                outcome: OutcomeV1::Passed,
                duration_ms: 18,
                instrumented_duration_ms: Some(28),
                signals: BTreeMap::from([
                    (SignalFamilyV1::Regions, bitmap(&[3, 4])),
                    (SignalFamilyV1::Branches, bitmap(&[11, 12])),
                ]),
                mutation_quality: None,
            },
        ],
        signal_elements: vec![
            signal_element(
                SignalFamily::Branches,
                10,
                "src/lib.rs:40:1=>true",
                "branch a",
            ),
            signal_element(
                SignalFamily::Branches,
                11,
                "src/lib.rs:40:1=>false",
                "branch b",
            ),
            signal_element(SignalFamily::Regions, 1, "src/lib.rs:10:1-10:8", "region a"),
            signal_element(SignalFamily::Regions, 2, "src/lib.rs:12:1-12:8", "region b"),
            signal_element(SignalFamily::Regions, 3, "src/lib.rs:14:1-14:8", "region c"),
            signal_element(SignalFamily::Regions, 4, "src/lib.rs:16:1-16:8", "region d"),
        ],
        portfolios: vec![
            PortfolioV1 {
                name: PortfolioNameV1::Exact,
                selected: vec![
                    (&test_key("crate-a", "alpha")).into(),
                    (&test_key("crate-a", "beta")).into(),
                ],
                estimated_work_ms: 30,
                covered: BTreeMap::from([
                    (SignalFamilyV1::Regions, 4),
                    (SignalFamilyV1::Branches, 3),
                ]),
                observable: BTreeMap::from([
                    (SignalFamilyV1::Regions, 4),
                    (SignalFamilyV1::Branches, 3),
                ]),
                verified: true,
                evidence: vec![
                    PortfolioEvidenceV1 {
                        key: (&test_key("crate-a", "alpha")).into(),
                        evidence: SelectionEvidenceV1::Mandatory {
                            family: SignalFamilyV1::Regions,
                            element_count: 2,
                        },
                    },
                    PortfolioEvidenceV1 {
                        key: (&test_key("crate-a", "beta")).into(),
                        evidence: SelectionEvidenceV1::Marginal {
                            new_elements: BTreeMap::from([
                                (SignalFamilyV1::Regions, 1),
                                (SignalFamilyV1::Branches, 1),
                            ]),
                            cost_ms: 18,
                        },
                    },
                ],
            },
            PortfolioV1 {
                name: PortfolioNameV1::P95,
                selected: vec![(&test_key("crate-a", "alpha")).into()],
                estimated_work_ms: 12,
                covered: BTreeMap::from([
                    (SignalFamilyV1::Regions, 3),
                    (SignalFamilyV1::Branches, 2),
                ]),
                observable: BTreeMap::from([
                    (SignalFamilyV1::Regions, 4),
                    (SignalFamilyV1::Branches, 3),
                ]),
                verified: false,
                evidence: vec![PortfolioEvidenceV1 {
                    key: (&test_key("crate-a", "beta")).into(),
                    evidence: SelectionEvidenceV1::Dominated {
                        by: (&test_key("crate-a", "alpha")).into(),
                    },
                }],
            },
        ],
        pareto: vec![ParetoPointV1 {
            selected: vec![
                (&test_key("crate-a", "alpha")).into(),
                (&test_key("crate-a", "beta")).into(),
            ],
            estimated_work_ms: 30,
            covered: BTreeMap::from([(SignalFamilyV1::Regions, 4), (SignalFamilyV1::Branches, 3)]),
            observable: BTreeMap::from([
                (SignalFamilyV1::Regions, 4),
                (SignalFamilyV1::Branches, 3),
            ]),
        }],
        validation: Some(ValidationV1 {
            verified: true,
            expected: BTreeMap::from([(SignalFamilyV1::Regions, 4), (SignalFamilyV1::Branches, 3)]),
            missing: BTreeMap::from([
                (SignalFamilyV1::Regions, bitmap(&[])),
                (SignalFamilyV1::Branches, bitmap(&[])),
            ]),
            unexpected: BTreeMap::from([
                (SignalFamilyV1::Regions, bitmap(&[])),
                (SignalFamilyV1::Branches, bitmap(&[])),
            ]),
            observed_wall_time_ms: 42,
        }),
        diagnostics: vec![DiagnosticV1 {
            phase: CampaignPhaseV1::Validate,
            code: "exact_validation".to_owned(),
            summary: "Exact validation succeeded".to_owned(),
            detail_path: Some("diagnostics/exact.txt".to_owned()),
            truncated: false,
        }],
        mutation_summary: None,
    })
}

fn test_key(target_name: &str, name: &str) -> TestKey {
    TestKey {
        package_id: "pkg:crate-a".to_owned(),
        target_kind: "lib".to_owned(),
        target_name: target_name.to_owned(),
        binary_id: format!("{target_name}-bin"),
        name: name.to_owned(),
        build_platform: BuildPlatform::Host,
    }
}

fn signal_element(
    family: SignalFamily,
    element_id: u32,
    canonical_key: &str,
    label: &str,
) -> SignalElementV1 {
    SignalElementV1 {
        family: family.into(),
        element_id,
        canonical_key: canonical_key.to_owned(),
        display: BTreeMap::from([("label".to_owned(), label.to_owned())]),
    }
}

fn bitmap(elements: &[u32]) -> BitmapV1 {
    let bitmap = elements.iter().copied().collect::<RoaringBitmap>();
    let mut bytes = Vec::new();
    bitmap.serialize_into(&mut bytes).unwrap();

    BitmapV1 {
        encoding: "roaring-base64".to_owned(),
        data: STANDARD.encode(bytes),
    }
}

fn unique_temp_path(prefix: &str) -> std::path::PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();

    std::env::temp_dir().join(format!("testsweeper-{prefix}-{nanos}.json"))
}
