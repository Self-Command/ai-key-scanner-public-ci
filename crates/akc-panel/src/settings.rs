//! `GET/PUT /api/settings` (Task 5.6).
//!
//! Settings live in `appsetting`.  `gitee_token` is the only encrypted entry:
//! the `encrypted` column is a bool flag and the value is a Fernet token
//! (`DESIGN.md` 6.2).  The token is never read back: only `gitee_token_set`,
//! `gitee_token_masked` and `gitee_token_updated_at` leave the panel.

use std::collections::HashMap;

use axum::Json;
use axum::extract::State;
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::{
    ApiError, ApiJson, ApiResult, AppState, check_bound, check_choice, iso_utc, to_json,
};
use crate::auth::CurrentUser;
use crate::crypto::mask_key;
use crate::store::SettingRow;

/// Default value of every plain setting (0.3.0 `settings.DEFAULTS`).
pub const DEFAULTS: [(&str, &str); 10] = [
    ("default_max_repos", "100"),
    ("default_scan_mode", "\"head\""),
    ("kingfisher_bin", "\"\""),
    ("head_workers", "4"),
    ("history_workers", "2"),
    ("validate_findings", "false"),
    ("validation_timeout", "6.0"),
    ("manual_validation_timeout", "30.0"),
    ("validation_concurrency", "8"),
    ("validation_minimal", "true"),
];

/// `PUT /api/settings` body: every field optional (`exclude_none` semantics).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SettingsUpdate {
    /// Gitee token; encrypted at rest.
    pub gitee_token: Option<String>,
    /// Default discovery target.
    pub default_max_repos: Option<i64>,
    /// `head` or `full-history`.
    pub default_scan_mode: Option<String>,
    /// Kingfisher binary override.
    pub kingfisher_bin: Option<String>,
    /// HEAD workers.
    pub head_workers: Option<i64>,
    /// Full-history workers.
    pub history_workers: Option<i64>,
    /// Validate after scanning.
    pub validate_findings: Option<bool>,
    /// Per-probe timeout.
    pub validation_timeout: Option<f64>,
    /// Manual validation timeout.
    pub manual_validation_timeout: Option<f64>,
    /// Validation concurrency.
    pub validation_concurrency: Option<i64>,
    /// Minimal validation requests.
    pub validation_minimal: Option<bool>,
}

/// One stored setting, already decoded.
#[derive(Debug, Clone)]
pub struct Decoded {
    /// Plain value, or the decrypted token for `gitee_token`.
    pub value: Value,
    /// When the row was written.
    pub updated_at: chrono::DateTime<Utc>,
}

/// Find one setting row by key.
#[must_use]
pub fn stored_setting(rows: &[SettingRow], key: &str) -> Option<SettingRow> {
    rows.iter().find(|row| row.key == key).cloned()
}

/// Load every setting, decrypting the ones flagged `encrypted`.
///
/// # Errors
///
/// `500` when the store fails; a value that is not JSON is skipped exactly like
/// 0.3.0's `_value`.
async fn decoded(state: &AppState) -> ApiResult<HashMap<String, Decoded>> {
    let rows = state
        .panel_store
        .load_settings()
        .await
        .map_err(|error| ApiError::from_store(&error, "settings.load"))?;
    let mut values = HashMap::new();
    for row in rows {
        let value = if row.encrypted {
            Value::String(state.sealer.open(&row.value))
        } else {
            serde_json::from_str(&row.value).unwrap_or(Value::Null)
        };
        values.insert(
            row.key,
            Decoded {
                value,
                updated_at: row.updated_at,
            },
        );
    }
    Ok(values)
}

/// Build the 15-key settings payload.
///
/// # Errors
///
/// `500` when the store fails.
pub async fn payload(state: &AppState) -> ApiResult<Value> {
    let values = decoded(state).await?;
    let token = values
        .get("gitee_token")
        .and_then(|entry| entry.value.as_str())
        .unwrap_or_default()
        .to_owned();
    let mut data = serde_json::Map::new();
    data.insert("gitee_token_set".to_owned(), Value::Bool(!token.is_empty()));
    data.insert(
        "gitee_token_masked".to_owned(),
        Value::String(if token.is_empty() {
            String::new()
        } else {
            mask_key(&token)
        }),
    );
    for (key, default) in DEFAULTS {
        let fallback: Value = serde_json::from_str(default).unwrap_or(Value::Null);
        let value = values
            .get(key)
            .map_or(fallback.clone(), |entry| entry.value.clone());
        data.insert(
            key.to_owned(),
            if value.is_null() { fallback } else { value },
        );
    }
    let stored_kingfisher = data
        .get("kingfisher_bin")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let effective = if stored_kingfisher.is_empty() {
        state.config.kingfisher_bin.clone()
    } else {
        stored_kingfisher
    };
    data.insert(
        "kingfisher_bin".to_owned(),
        Value::String(effective.clone()),
    );
    data.insert(
        "effective_kingfisher_bin".to_owned(),
        Value::String(effective.clone()),
    );
    let source = if data
        .get("kingfisher_bin")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty() && !state.config.kingfisher_bin.is_empty())
    {
        "settings"
    } else if state.config.kingfisher_bin.is_empty() {
        "unset"
    } else {
        "environment"
    };
    data.insert(
        "kingfisher_bin_source".to_owned(),
        Value::String(source.to_owned()),
    );
    data.insert(
        "gitee_token_updated_at".to_owned(),
        values.get("gitee_token").map_or(Value::Null, |entry| {
            Value::String(iso_utc(entry.updated_at))
        }),
    );
    Ok(Value::Object(data))
}

/// `GET /api/settings`.
///
/// # Errors
///
/// `401` without a session; `500` on store failure.
pub async fn get_settings(
    State(state): State<AppState>,
    _user: CurrentUser,
) -> ApiResult<Json<Value>> {
    Ok(Json(payload(&state).await?))
}

/// `PUT /api/settings`.
///
/// # Errors
///
/// `401`, `403` (CSRF), `422` for out-of-range values and `500` on store
/// failure.
pub async fn update_settings(
    State(state): State<AppState>,
    context: crate::app::ClientContext,
    _user: CurrentUser,
    ApiJson(update): ApiJson<SettingsUpdate>,
) -> ApiResult<Json<Value>> {
    if let Some(value) = update.default_max_repos {
        check_bound("default_max_repos", value, 1, i64::MAX)?;
    }
    if let Some(value) = &update.default_scan_mode {
        check_choice("default_scan_mode", value, &["head", "full-history"])?;
    }
    if let Some(value) = update.head_workers {
        check_bound("head_workers", value, 1, i64::MAX)?;
    }
    if let Some(value) = update.history_workers {
        check_bound("history_workers", value, 1, i64::MAX)?;
    }
    if let Some(value) = update.validation_timeout {
        check_bound("validation_timeout", value, 1.0, 120.0)?;
    }
    if let Some(value) = update.manual_validation_timeout {
        check_bound("manual_validation_timeout", value, 1.0, 300.0)?;
    }
    if let Some(value) = update.validation_concurrency {
        check_bound("validation_concurrency", value, 1, 64)?;
    }

    let mut written: Vec<String> = Vec::new();
    let mut writes: Vec<SettingRow> = Vec::new();
    let mut push = |key: &str, value: String, encrypted: bool| {
        written.push(key.to_owned());
        writes.push(SettingRow {
            key: key.to_owned(),
            value,
            encrypted,
            updated_at: Utc::now(),
        });
    };
    if let Some(token) = &update.gitee_token {
        push("gitee_token", state.sealer.seal(token), true);
    }
    macro_rules! plain {
        ($field:ident, $key:literal, $value:expr) => {
            if let Some(value) = $value {
                push(
                    $key,
                    serde_json::to_string(&value).unwrap_or_else(|_| "null".to_owned()),
                    false,
                );
            }
        };
    }
    plain!(
        default_max_repos,
        "default_max_repos",
        update.default_max_repos
    );
    plain!(
        default_scan_mode,
        "default_scan_mode",
        update.default_scan_mode.clone()
    );
    plain!(
        kingfisher_bin,
        "kingfisher_bin",
        update.kingfisher_bin.clone()
    );
    plain!(head_workers, "head_workers", update.head_workers);
    plain!(history_workers, "history_workers", update.history_workers);
    plain!(
        validate_findings,
        "validate_findings",
        update.validate_findings
    );
    plain!(
        validation_timeout,
        "validation_timeout",
        update.validation_timeout
    );
    plain!(
        manual_validation_timeout,
        "manual_validation_timeout",
        update.manual_validation_timeout
    );
    plain!(
        validation_concurrency,
        "validation_concurrency",
        update.validation_concurrency
    );
    plain!(
        validation_minimal,
        "validation_minimal",
        update.validation_minimal
    );

    for setting in &writes {
        state
            .panel_store
            .save_setting(setting)
            .await
            .map_err(|error| ApiError::from_store(&error, "settings.save"))?;
    }
    written.sort();
    state
        .audit("settings.update", "", &context, json!({"keys": written}))
        .await;
    state
        .realtime
        .publish("settings.updated", json!({"keys": written}));
    Ok(Json(to_json(&payload(&state).await?)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_0_3_0_settings() {
        let defaults: HashMap<&str, Value> = DEFAULTS
            .iter()
            .map(|(key, value)| (*key, serde_json::from_str(value).expect("json")))
            .collect();
        assert_eq!(defaults["default_max_repos"], json!(100));
        assert_eq!(defaults["default_scan_mode"], json!("head"));
        assert_eq!(defaults["validation_timeout"], json!(6.0));
        assert_eq!(defaults["manual_validation_timeout"], json!(30.0));
        assert_eq!(defaults["validation_concurrency"], json!(8));
        assert_eq!(defaults["validation_minimal"], json!(true));
    }

    #[test]
    fn an_empty_body_keeps_every_setting() {
        let update: SettingsUpdate = serde_json::from_value(json!({})).expect("body");
        assert!(update.gitee_token.is_none());
        assert!(update.default_max_repos.is_none());
        assert!(update.validation_minimal.is_none());
    }
}
