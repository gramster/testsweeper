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

    use super::{portfolio_filterset, predicate};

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
