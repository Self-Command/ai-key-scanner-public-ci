//! The frozen `events.jsonl` vocabulary.
//!
//! The names and payloads follow the 0.3.0 implementation: `pipeline.py`'s
//! `EventWriter.emit(...)` calls and the panel's
//! `ingest._apply_progress_event` reads. The event set is exactly the twelve
//! events frozen in design appendix C; `range_*` event names and the
//! speculative `file_*`/`history_*`/`validation_*` events do not exist.
//!
//! Every line is `{"event": "...", "ts": "...", <payload fields>}`. The line is
//! serialized without a trailing newline; callers append `\n` when writing the
//! ledger. This module performs no IO: the timestamp is supplied by
//! [`Event::to_json_line_at`] or read from the wall clock by
//! [`Event::to_json_line`].

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{Map, Value};

use crate::models::Candidate;
use crate::time::format_rfc3339;

/// One scanner event.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event")]
pub enum Event {
    /// Emitted once when the pipeline starts.
    #[serde(rename = "pipeline_start")]
    PipelineStart {
        /// `head` or `full-history`.
        scan_mode: String,
        /// Discovery mode (`auto`, `keyword`, ...).
        discovery_mode: String,
        /// Discovery look-back window in days.
        since_days: u32,
        /// Discovery cutoff timestamp.
        cutoff: String,
        /// Maximum accepted stars.
        max_stars: u32,
        /// Maximum accepted forks.
        max_forks: u32,
        /// Maximum repositories to scan.
        max_repos: u32,
        /// Range key from the removed range-id channel; nullable.
        #[serde(skip_serializing_if = "Option::is_none")]
        range_key: Option<String>,
        /// Range top id from the removed range-id channel; nullable.
        #[serde(skip_serializing_if = "Option::is_none")]
        range_top_id: Option<u64>,
        /// Range bottom id from the removed range-id channel; nullable.
        #[serde(skip_serializing_if = "Option::is_none")]
        range_bottom_id: Option<u64>,
        /// Concurrent HEAD workers.
        head_workers: u32,
        /// Concurrent full-history workers.
        history_workers: u32,
        /// Validation mode recorded by 0.3.0 (`optional_not_run`, ...).
        validation_mode: String,
    },
    /// Emitted once when the pipeline finishes.
    #[serde(rename = "pipeline_done")]
    PipelineDone {
        /// Wall-clock duration in seconds.
        duration_s: f64,
        /// Repositories completed.
        repos: u64,
        /// Requested repository target.
        target_repos: u32,
        /// Repositories missing versus the target.
        shortfall: u64,
        /// Repositories rejected by the owner cap.
        owner_capped: u64,
        /// Discovery completion reason.
        completion_reason: String,
        /// Raw candidates.
        raw: u64,
        /// Obvious fakes dropped.
        fake: u64,
        /// Surviving candidate occurrences.
        survivors: u64,
        /// Unique survivors by fingerprint.
        unique: u64,
        /// `report.json` path, when produced.
        #[serde(skip_serializing_if = "Option::is_none")]
        json: Option<String>,
        /// `report.md` path, when produced.
        #[serde(skip_serializing_if = "Option::is_none")]
        markdown: Option<String>,
    },
    /// A discovery request failed.
    #[serde(rename = "discovery_error")]
    DiscoveryError {
        /// Error text (already redacted).
        error: String,
    },
    /// Emitted after discovery ends, successful or not.
    #[serde(rename = "discovery_done")]
    DiscoveryDone {
        /// Number of repositories discovered.
        discovered: u64,
        /// Discovery engine health snapshot.
        health: Value,
        /// Discovery completion reason.
        completion_reason: String,
        /// Gitee requests made.
        requests: u64,
        /// Gitee request retries.
        retries: u64,
        /// Rate-limit waits.
        rate_limit_waits: u64,
        /// Total seconds spent waiting on rate limits.
        rate_limit_wait_seconds: f64,
    },
    /// A repository entered the scan queue.
    #[serde(rename = "repo_discovered")]
    RepoDiscovered {
        /// Ordinal within the run.
        n: u64,
        /// Repository name.
        repo: String,
        /// Gitee repository id, when known.
        #[serde(skip_serializing_if = "Option::is_none")]
        repo_id: Option<i64>,
        /// Gitee creation timestamp.
        created_at: String,
        /// Stars at discovery time.
        stars: u64,
        /// Forks at discovery time.
        forks: u64,
        /// Discovery source.
        source: String,
    },
    /// Repository detail lookup failed.
    #[serde(rename = "repo_detail_error")]
    RepoDetailError {
        /// Repository name.
        repo: String,
        /// Error text.
        error: String,
    },
    /// A seed JSON file referenced by the caller does not exist.
    #[serde(rename = "seed_missing")]
    SeedMissing {
        /// Seed path.
        path: String,
    },
    /// A scanner started working on a repository.
    #[serde(rename = "repo_scan_start")]
    RepoScanStart {
        /// Repository name.
        repo: String,
        /// Branch or ref being scanned.
        branch: String,
    },
    /// A scanner finished a repository, successfully or not.
    #[serde(rename = "repo_scan_done")]
    RepoScanDone {
        /// Repository name.
        repo: String,
        /// Empty on success; the failure reason otherwise.
        error: String,
        /// Wall-clock duration in seconds.
        duration_s: f64,
        /// Raw candidates.
        raw: u64,
        /// Obvious fakes dropped.
        fake: u64,
        /// Survivors.
        survivors: u64,
        /// Number of repositories completed so far.
        progressed: u64,
    },
    /// A repository scan is being retried.
    #[serde(rename = "repo_retry")]
    RepoRetry {
        /// Repository name.
        repo: String,
        /// 1-based retry number.
        attempt: u32,
        /// Maximum attempts for this repository.
        max_attempts: u32,
        /// Error that triggered the retry.
        error: String,
        /// Delay before the retry, in seconds.
        wait_s: f64,
    },
    /// The Gitee client waited for a rate-limit window.
    #[serde(rename = "rate_limit_wait")]
    RateLimitWait {
        /// Wait duration in seconds.
        seconds: f64,
        /// Client retry counter at the time of the wait.
        retries: u64,
    },
    /// A candidate survived policy.
    ///
    /// The payload is the 0.3.0 `Candidate.to_public_dict()` shape plus the
    /// `new_fingerprint` and `ttfh_s` fields added by `_on_finding`. Fields that
    /// exist only on the Rust `Candidate` (for example `candidate_class`) are
    /// deliberately not part of the frozen 0.3.0 event payload.
    #[serde(rename = "finding")]
    Finding {
        /// 0.3.0 finding payload.
        payload: Box<FindingPayload>,
    },
}

impl Event {
    /// Construct a `finding` event from a candidate.
    pub fn finding(candidate: &Candidate, new_fingerprint: bool, ttfh_s: f64) -> Self {
        Event::Finding {
            payload: Box::new(FindingPayload::from_candidate(
                candidate,
                new_fingerprint,
                ttfh_s,
            )),
        }
    }

    /// The frozen event name.
    pub fn name(&self) -> &'static str {
        self.parts().name
    }

    /// The repository name, when the event carries one.
    pub fn repo(&self) -> Option<&str> {
        self.parts().repo
    }

    /// Serialize to a single JSON line **without** a trailing newline.
    ///
    /// The timestamp is taken from the wall clock. Use [`Event::to_json_line_at`]
    /// when a deterministic timestamp is required.
    pub fn to_json_line(&self) -> String {
        self.to_json_line_at(Utc::now())
    }

    /// Serialize to a single JSON line with an explicit timestamp.
    pub fn to_json_line_at(&self, ts: DateTime<Utc>) -> String {
        let parts = self.parts();
        let payload = match serde_json::to_value(self) {
            Ok(Value::Object(mut object)) => {
                object.remove("event");
                // A finding payload is flattened into the event object, as in
                // 0.3.0 where `EventWriter.emit("finding", **payload)` is used.
                if let Some(Value::Object(finding)) = object.remove("payload") {
                    object.extend(finding);
                }
                object
            }
            _ => Map::new(),
        };

        let envelope = EventEnvelope {
            event: parts.name,
            ts: format_rfc3339(ts),
            payload,
        };
        serde_json::to_string(&envelope)
            .unwrap_or_else(|_| format!("{{\"event\":\"{}\",\"ts\":\"\"}}", parts.name))
    }

    fn parts(&self) -> EventParts<'_> {
        match self {
            Event::PipelineStart { .. } => EventParts {
                name: "pipeline_start",
                repo: None,
            },
            Event::PipelineDone { .. } => EventParts {
                name: "pipeline_done",
                repo: None,
            },
            Event::DiscoveryError { .. } => EventParts {
                name: "discovery_error",
                repo: None,
            },
            Event::DiscoveryDone { .. } => EventParts {
                name: "discovery_done",
                repo: None,
            },
            Event::RepoDiscovered { repo, .. } => EventParts {
                name: "repo_discovered",
                repo: Some(repo.as_str()),
            },
            Event::RepoDetailError { repo, .. } => EventParts {
                name: "repo_detail_error",
                repo: Some(repo.as_str()),
            },
            Event::SeedMissing { .. } => EventParts {
                name: "seed_missing",
                repo: None,
            },
            Event::RepoScanStart { repo, .. } => EventParts {
                name: "repo_scan_start",
                repo: Some(repo.as_str()),
            },
            Event::RepoScanDone { repo, .. } => EventParts {
                name: "repo_scan_done",
                repo: Some(repo.as_str()),
            },
            Event::RepoRetry { repo, .. } => EventParts {
                name: "repo_retry",
                repo: Some(repo.as_str()),
            },
            Event::RateLimitWait { .. } => EventParts {
                name: "rate_limit_wait",
                repo: None,
            },
            Event::Finding { payload } => EventParts {
                name: "finding",
                repo: Some(payload.repo.as_str()),
            },
        }
    }
}

/// The 0.3.0 `finding` event payload.
///
/// This mirrors `Candidate.to_public_dict()` at commit `e2911a8` plus
/// `new_fingerprint` and `ttfh_s` from `PipelineRunner._on_finding`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FindingPayload {
    /// Repository (`owner/repo`).
    pub repo: String,
    /// Provider id.
    pub provider: String,
    /// Rule key type.
    pub key_type: String,
    /// Raw secret.
    pub raw_key: String,
    /// Stable key fingerprint.
    pub fingerprint: String,
    /// Repository-relative path.
    pub path: String,
    /// 1-based line number.
    pub line: u64,
    /// Matching line.
    pub line_text: String,
    /// Git scope.
    pub scope: String,
    /// Git blob object id.
    pub blob_oid: String,
    /// Match confidence, rounded to three decimals as 0.3.0 does.
    pub confidence: f64,
    /// Legacy candidate status.
    pub status: String,
    /// Human-readable reason codes.
    pub reasons: Vec<String>,
    /// Rule that produced the match.
    pub match_reason: String,
    /// Whether the candidate came from the canary repository.
    pub is_canary: bool,
    /// Discovery query that led to the repository.
    pub discovery_query: String,
    /// Validation state.
    pub validation_status: String,
    /// Validation method.
    pub validation_method: String,
    /// Quota state.
    pub quota_status: String,
    /// Quota model.
    pub quota_kind: String,
    /// Raw quota payload.
    pub quota_raw: String,
    /// Whether the fingerprint was new in this run.
    pub new_fingerprint: bool,
    /// Time to first hit, in seconds.
    pub ttfh_s: f64,
}

impl FindingPayload {
    /// Build the payload from the Rust candidate model.
    ///
    /// `confidence` and `ttfh_s` are rounded to three decimals, matching the
    /// Python `round(value, 3)` calls in `to_public_dict` / `_on_finding`.
    pub fn from_candidate(candidate: &Candidate, new_fingerprint: bool, ttfh_s: f64) -> Self {
        Self {
            repo: candidate.repo.clone(),
            provider: candidate.provider.clone(),
            key_type: candidate.key_type.clone(),
            raw_key: candidate.raw_key.clone(),
            fingerprint: candidate.fingerprint.clone(),
            path: candidate.path.clone(),
            line: candidate.line,
            line_text: candidate.line_text.clone(),
            scope: candidate.scope.clone(),
            blob_oid: candidate.blob_oid.clone(),
            confidence: round3(candidate.confidence),
            status: candidate.status.clone(),
            reasons: candidate.reasons.clone(),
            match_reason: candidate.match_reason.clone(),
            is_canary: candidate.is_canary,
            discovery_query: candidate.discovery_query.clone(),
            validation_status: candidate.validation_status.clone(),
            validation_method: candidate.validation_method.clone(),
            quota_status: candidate.quota_status.clone(),
            quota_kind: candidate.quota_kind.clone(),
            quota_raw: candidate.quota_raw.clone(),
            new_fingerprint,
            ttfh_s: round3(ttfh_s),
        }
    }
}

/// Envelope printed for every event, with the frozen field order.
#[derive(Serialize)]
struct EventEnvelope<'a> {
    event: &'a str,
    ts: String,
    #[serde(flatten)]
    payload: Map<String, Value>,
}

struct EventParts<'a> {
    name: &'static str,
    repo: Option<&'a str>,
}

/// Round to three decimals like Python's `round(value, 3)`.
fn round3(value: f64) -> f64 {
    if !value.is_finite() {
        return value;
    }
    format!("{value:.3}").parse::<f64>().unwrap_or(value)
}
