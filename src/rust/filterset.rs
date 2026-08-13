use crate::model::TestKey;

pub fn predicate(key: &TestKey) -> String {
    format!(
        "binary_id(={}) & test(={})",
        escape_value(&key.binary_id),
        escape_value(&key.name)
    )
}

pub fn portfolio_filterset(keys: &[TestKey]) -> String {
    keys.iter()
        .map(|key| format!("({})", predicate(key)))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// `run`'s nextest filter: the selected portfolio, plus (unless
/// `all_observed` is empty -- an old manifest predating this feature)
/// anything not in `all_observed` at all, so a test written since the
/// campaign's last `analyze` runs alongside the portfolio automatically.
/// Nextest evaluates the `not (...)` clause against whatever it discovers
/// live, so this needs no discovery pass of its own.
///
/// A default-`#[ignore]`d test is technically present in the `not (...)`
/// clause: `all_observed_tests` is built from analyze's discovery, which
/// drops ignored tests, so an ignored test is absent from `all_observed`
/// and therefore filterset-matches as "new". This is safe: nextest applies
/// ignore-status filtering as a layer independent of (in addition to)
/// filterset matching, so a filterset match alone never overrides
/// `#[ignore]` without an explicit `--run-ignored` flag. The test still
/// doesn't actually run.
pub fn run_filterset(selected: &[TestKey], all_observed: &[TestKey]) -> String {
    if all_observed.is_empty() {
        return portfolio_filterset(selected);
    }
    let observed_clause = portfolio_filterset(all_observed);
    if selected.is_empty() {
        return format!("not ({observed_clause})");
    }
    // No extra outer parens around the selected side: `portfolio_filterset`
    // already wraps each key's predicate, so its output is a complete,
    // self-contained term (or an already-`|`-joined chain of them); OR is
    // associative, and `not (...)` is already fully self-contained via its
    // own parens, so `<selected> | not (<observed>)` is unambiguous without
    // wrapping the whole selected side again. Verified directly against the
    // test below -- don't add a second layer of parens here without also
    // updating that test's expected string to match.
    format!(
        "{} | not ({observed_clause})",
        portfolio_filterset(selected)
    )
}

fn escape_value(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            '/' => escaped.push_str("\\/"),
            ')' => escaped.push_str("\\)"),
            ',' => escaped.push_str("\\,"),
            other => escaped.push(other),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use crate::model::{BuildPlatform, TestKey};

    use super::{portfolio_filterset, predicate, run_filterset};

    #[test]
    fn escapes_filterset_control_characters() {
        let key = key_with("binary)id", "case,with\\slashes\nand newline");

        assert_eq!(
            predicate(&key),
            "binary_id(=binary\\)id) & test(=case\\,with\\\\slashes\\nand newline)"
        );
    }

    #[test]
    fn escapes_all_nextest_filterset_control_characters_without_shell_quotes() {
        let key = key_with("bin/with\ttabs", "case\rwith/slash");

        assert_eq!(
            predicate(&key),
            "binary_id(=bin\\/with\\ttabs) & test(=case\\rwith\\/slash)"
        );
    }

    #[test]
    fn portfolio_filterset_ors_selected_exact_predicates() {
        let keys = vec![key_with("bin-a", "alpha"), key_with("bin-b", "beta")];

        assert_eq!(
            portfolio_filterset(&keys),
            "(binary_id(=bin-a) & test(=alpha)) | (binary_id(=bin-b) & test(=beta))"
        );
    }

    #[test]
    fn run_filterset_unions_selected_with_negated_observed_set() {
        let selected = vec![key_with("bin-a", "alpha")];
        let observed = vec![key_with("bin-a", "alpha"), key_with("bin-b", "beta")];

        assert_eq!(
            run_filterset(&selected, &observed),
            "(binary_id(=bin-a) & test(=alpha)) | not ((binary_id(=bin-a) & test(=alpha)) | (binary_id(=bin-b) & test(=beta)))"
        );
    }

    #[test]
    fn run_filterset_falls_back_to_portfolio_only_when_observed_is_empty() {
        let selected = vec![key_with("bin-a", "alpha")];

        assert_eq!(
            run_filterset(&selected, &[]),
            portfolio_filterset(&selected),
            "an old manifest with no recorded observed set must behave exactly like today, \
             not treat every live-discovered test as new"
        );
    }

    #[test]
    fn run_filterset_handles_a_portfolio_that_selected_no_tests() {
        let observed = vec![key_with("bin-a", "alpha")];

        assert_eq!(
            run_filterset(&[], &observed),
            "not ((binary_id(=bin-a) & test(=alpha)))",
            "must not emit an empty () group for the selected side"
        );
    }

    fn key_with(binary_id: &str, name: &str) -> TestKey {
        TestKey {
            package_id: "path+file:///workspace#fixture@0.1.0".to_owned(),
            target_kind: "lib".to_owned(),
            target_name: "fixture".to_owned(),
            binary_id: binary_id.to_owned(),
            name: name.to_owned(),
            build_platform: BuildPlatform::Target,
        }
    }
}
