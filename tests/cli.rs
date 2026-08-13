use assert_cmd::Command;
use predicates::prelude::*;

#[test]
fn help_lists_the_four_v1_commands() {
    let mut cmd = Command::cargo_bin("testsweeper").unwrap();
    cmd.arg("--help").assert().success().stdout(
        predicate::str::contains("doctor")
            .and(predicate::str::contains("analyze"))
            .and(predicate::str::contains("report"))
            .and(predicate::str::contains("run")),
    );
}
