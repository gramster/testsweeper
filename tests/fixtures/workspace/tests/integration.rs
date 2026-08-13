#[test]
fn integration_covers_public_api() {
    assert_eq!(testsweeper_fixture::classify(4), "even");
}
