//! Tolerant JSON accessors shared by the widget and official API parsers.
//!
//! Gitee's widget search wraps every field in a one-element array (Elasticsearch
//! style) while the official API returns scalars. The helpers below accept both
//! shapes and never panic on unexpected types.

use std::collections::BTreeMap;

use serde_json::Value;

/// Map a JSON value to its string form, taking the first array element.
pub(crate) fn as_string(value: Option<&Value>) -> String {
    match value.map(first) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

/// Map a JSON value to a non-empty string, taking the first array element.
pub(crate) fn as_opt_string(value: Option<&Value>) -> Option<String> {
    let text = as_string(value);
    (!text.is_empty()).then_some(text)
}

/// Map a JSON value to an unsigned integer, accepting numeric strings.
pub(crate) fn as_u64(value: Option<&Value>) -> u64 {
    match value.map(first) {
        Some(Value::Number(number)) => number.as_u64().unwrap_or(0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// Map a JSON value to a signed integer, accepting numeric strings.
pub(crate) fn as_i64(value: Option<&Value>) -> Option<i64> {
    match value.map(first) {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_u64().and_then(|value| i64::try_from(value).ok())),
        Some(Value::String(text)) => text.trim().parse().ok(),
        _ => None,
    }
}

/// Map a JSON value to a boolean.
pub(crate) fn as_bool(value: Option<&Value>) -> bool {
    match value.map(first) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_u64().is_some_and(|value| value != 0),
        Some(Value::String(text)) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        ),
        _ => false,
    }
}

/// Read a repository-search style `topics` array.
///
/// Gitee has returned both `["ai"]` and `[{"name": "ai"}]` over time; both
/// shapes are accepted and unknown entries are ignored.
pub(crate) fn as_string_list(value: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            Value::String(text) if !text.is_empty() => Some(text.clone()),
            Value::Object(object) => object
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .map(ToOwned::to_owned),
            _ => None,
        })
        .collect()
}

/// Read a widget field that may be a scalar or a one-element array.
pub(crate) fn field<'a>(fields: &'a BTreeMap<String, Value>, key: &str) -> Option<&'a Value> {
    fields.get(key).map(first)
}

/// Borrow the first element of an array, or the value itself.
fn first(value: &Value) -> &Value {
    match value {
        Value::Array(items) => items.first().unwrap_or(&Value::Null),
        value => value,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn accepts_scalars_and_widget_arrays() {
        let fields = BTreeMap::from([
            ("stars".to_owned(), json!([3])),
            ("forks".to_owned(), json!("7")),
            ("fork".to_owned(), json!([1])),
            ("language".to_owned(), json!([""])),
        ]);
        assert_eq!(as_u64(field(&fields, "stars")), 3);
        assert_eq!(as_u64(field(&fields, "forks")), 7);
        assert!(as_bool(field(&fields, "fork")));
        assert_eq!(as_opt_string(field(&fields, "language")), None);
        assert_eq!(as_string(None), "");
    }

    #[test]
    fn parses_topics_in_both_shapes() {
        assert_eq!(
            as_string_list(Some(&json!(["ai", "secrets"]))),
            ["ai".to_owned(), "secrets".to_owned()]
        );
        assert_eq!(
            as_string_list(Some(&json!([{"name": "ai"}]))),
            ["ai".to_owned()]
        );
        assert!(as_string_list(Some(&json!(null))).is_empty());
    }
}
