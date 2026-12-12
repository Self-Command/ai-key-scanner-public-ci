//! `GET /api/audit` (Task 5.6).
//!
//! 0.3.0 contract: page defaults to `1`, page size to `100` with a `500` cap,
//! filters `action` (exact), `target` (substring) and `q` (substring over
//! target/IP/user agent); rows are ordered by `created_at desc`
//! (`fixtures/api/endpoints.md` 14.1).

use axum::Json;
use axum::extract::State;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::app::{ApiError, ApiQuery, ApiResult, AppState, iso_utc, non_empty, page_params};
use crate::auth::CurrentUser;
use crate::store::AuditFilter;

/// Default page size of `GET /api/audit`.
pub const DEFAULT_PAGE_SIZE: u32 = 100;

/// Largest accepted page size of `GET /api/audit`.
pub const MAX_PAGE_SIZE: u32 = 500;

/// Query of `GET /api/audit`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct AuditQuery {
    /// One-based page.
    pub page: Option<u32>,
    /// Page size (`1..=500`).
    pub page_size: Option<u32>,
    /// Exact action.
    pub action: Option<String>,
    /// Target substring.
    pub target: Option<String>,
    /// Substring over target/IP/user agent.
    pub q: Option<String>,
}

/// `GET /api/audit`.
///
/// # Errors
///
/// `401` without a session; `422` for invalid paging; `500` on store failure.
pub async fn list_audit(
    State(state): State<AppState>,
    _user: CurrentUser,
    ApiQuery(query): ApiQuery<AuditQuery>,
) -> ApiResult<Json<Value>> {
    let (page, page_size) = page_params(
        query.page,
        query.page_size,
        DEFAULT_PAGE_SIZE,
        MAX_PAGE_SIZE,
    )?;
    let filter = AuditFilter {
        page,
        page_size,
        action: non_empty(query.action),
        target: non_empty(query.target),
        q: non_empty(query.q),
    };
    let result = state
        .panel_store
        .list_audits(&filter)
        .await
        .map_err(|error| ApiError::from_store(&error, "audit.list"))?;
    let items: Vec<Value> = result
        .items
        .iter()
        .map(|row| {
            json!({
                "id": row.id,
                "action": row.action,
                "target": row.target,
                "ip": row.ip,
                "user_agent": row.user_agent,
                "payload": row.payload,
                "created_at": iso_utc(row.created_at),
            })
        })
        .collect();
    Ok(Json(json!({
        "items": items,
        "total": result.total,
        "page": page,
        "page_size": page_size,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_0_3_0_audit_list() {
        assert_eq!(DEFAULT_PAGE_SIZE, 100);
        assert_eq!(MAX_PAGE_SIZE, 500);
        let query: AuditQuery = serde_json::from_value(json!({"action": "login"})).expect("query");
        assert_eq!(query.page, None);
        assert_eq!(query.action.as_deref(), Some("login"));
    }
}
