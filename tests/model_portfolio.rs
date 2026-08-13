use testsweeper::model::BasisPoints;

#[test]
fn basis_points_deserialization_rejects_values_above_10000() {
    let error = serde_json::from_str::<BasisPoints>("10001").unwrap_err();

    assert_eq!(
        error.to_string(),
        "basis points must be between 0 and 10000, got 10001"
    );
}

#[test]
fn basis_points_deserialization_accepts_10000() {
    let basis_points = serde_json::from_str::<BasisPoints>("10000").unwrap();

    assert_eq!(basis_points.get(), 10_000);
}
