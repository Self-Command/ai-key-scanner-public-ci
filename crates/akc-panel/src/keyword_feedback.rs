//! Export durable validation feedback to the CLI scheduler.
//!
//! PostgreSQL (`keywordfeedback`) is the source of truth.  The exporter writes
//! an append-only JSONL projection under the panel state directory; the CLI
//! applies each `event_key` idempotently and keeps the latest finding bucket.

use std::io::Write;
use std::time::Duration;

use serde_json::json;
use sqlx::Row;

use crate::app::AppState;

const POLL_INTERVAL: Duration = Duration::from_secs(2);
const BATCH: i64 = 200;

/// Run the exporter forever.  It is intentionally single-writer; the JSONL
/// append is idempotent from the consumer's perspective because every line
/// carries a globally unique `event_key`.
pub async fn run(state: AppState) {
    let Some(db) = state.db.clone() else {
        return;
    };
    let pool = db.pool().clone();
    loop {
        if let Err(error) = export_pending(&state, &pool).await {
            tracing::warn!(%error, "keyword feedback export failed");
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn export_pending(state: &AppState, pool: &sqlx::PgPool) -> Result<(), String> {
    let rows = sqlx::query(
        "SELECT k.id, k.event_key, k.run_id, k.finding_id, k.discovery_query, k.family_key,
                k.status, k.bucket, k.generation,
                COALESCE(NULLIF(s.params_json->>'scan_mode', ''), 'head') AS scan_mode
           FROM keywordfeedback k
           LEFT JOIN scanrun s ON s.id = k.run_id
          WHERE k.exported_at IS NULL
          ORDER BY k.id
          LIMIT $1",
    )
    .bind(BATCH)
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;

    for row in rows {
        let id: i64 = row.get("id");
        let scan_mode: String = row.get("scan_mode");
        let path = state.config.keyword_feedback_for(&scan_mode);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let bucket: String = row.get("bucket");
        let event = json!({
            "event_id": row.get::<String, _>("event_key"),
            "finding_key": format!(
                "{}:{}",
                row.get::<String, _>("run_id"),
                row.get::<i64, _>("finding_id")
            ),
            "generation": row.get::<i64, _>("generation"),
            "query": row.get::<String, _>("discovery_query"),
            "valid": i64::from(bucket == "valid"),
            "invalid": i64::from(bucket == "invalid"),
            "unverifiable": i64::from(bucket == "unverifiable"),
            "validation_done": 1,
            "high_value": 0,
            "failure": null,
        });
        let Ok(mut line) = serde_json::to_vec(&event) else {
            continue;
        };
        line.push(b'\n');
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|error| error.to_string())?;
        if file.write_all(&line).is_err() || file.sync_data().is_err() {
            continue;
        }
        sqlx::query("UPDATE keywordfeedback SET exported_at = now() WHERE id = $1")
            .bind(id)
            .execute(pool)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}
