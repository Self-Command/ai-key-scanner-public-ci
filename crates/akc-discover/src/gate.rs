//! Repository gate for keyword discovery.
//!
//! The gate is the Rust counterpart of 0.3.0's `DiscoveryService._accept_candidate`
//! plus the owner-cap check that lived in `Pipeline._enqueue_repo`. It rejects
//! a repository without emitting any side effect other than counting the
//! accepted repositories of the owner, and it always returns a stable reason
//! string so the discovery statistics match the 0.3.0 `health["filtered"]`
//! vocabulary.
//!
//! The gate is deliberately independent of the query channel: the same rules
//! also apply to explicitly seeded repositories.

use std::collections::{BTreeMap, HashSet};

use akc_core::config;
use akc_core::models::RepoInfo;
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::DiscoverError;

/// Gitee timestamps without an explicit offset are China Standard Time.
const GITEE_OFFSET_SECONDS: i32 = 8 * 60 * 60;

/// Repository filters applied after a detail round-trip.
///
/// The defaults match the 0.3.0 CLI pipeline: a 7-day creation window, at most
/// 5 stars and 5 forks, no forks, no size/language/topic/exclusion filter and
/// a cap of 3 repositories per owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GateConfig {
    /// Creation look-back window in days; the cutoff is `now - since_days`.
    pub since_days: u32,
    /// Optional creation lower bound (ISO-8601 or Gitee timestamp text).
    pub created_after: String,
    /// Optional creation upper bound; a repository created at or after it is
    /// rejected.
    pub created_before: String,
    /// Maximum accepted stars.
    pub max_stars: u32,
    /// Maximum accepted forks.
    pub max_forks: u32,
    /// Minimum accepted stars.
    pub min_stars: u32,
    /// Minimum accepted forks.
    pub min_forks: u32,
    /// Whether forked repositories are eligible.
    pub allow_fork: bool,
    /// Whether only forked repositories are eligible.
    pub only_fork: bool,
    /// Minimum repository size in KiB; 0 disables the filter. A repository
    /// reporting size 0 is never rejected by the size filters (0.3.0 rule).
    pub min_size_kb: u64,
    /// Maximum repository size in KiB; 0 disables the filter.
    pub max_size_kb: u64,
    /// Accepted primary languages (case-insensitive). Empty accepts every
    /// language; a repository reporting no language is also accepted.
    pub languages: Vec<String>,
    /// Accepted topics (case-insensitive). Empty accepts every topic; a
    /// repository reporting no topic is also accepted.
    pub topics: Vec<String>,
    /// Owners that are always rejected (case-insensitive).
    pub exclude_owners: Vec<String>,
    /// Repositories that are always rejected (case-insensitive `owner/repo`).
    pub exclude_repos: Vec<String>,
    /// Maximum accepted repositories per owner; 0 disables the cap.
    pub max_repos_per_owner: u32,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            since_days: config::DEFAULT_SINCE_DAYS,
            created_after: String::new(),
            created_before: String::new(),
            max_stars: config::DEFAULT_MAX_STARS,
            max_forks: config::DEFAULT_MAX_FORKS,
            min_stars: 0,
            min_forks: 0,
            allow_fork: false,
            only_fork: false,
            min_size_kb: 0,
            max_size_kb: 0,
            languages: Vec::new(),
            topics: Vec::new(),
            exclude_owners: Vec::new(),
            exclude_repos: Vec::new(),
            max_repos_per_owner: config::DEFAULT_MAX_REPOS_PER_OWNER,
        }
    }
}

/// Outcome of one gate evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    /// The repository is eligible and its owner count was incremented.
    Accept,
    /// The repository is rejected for the given reason.
    Reject(GateReason),
}

impl GateDecision {
    /// Whether the repository was accepted.
    pub const fn is_accept(self) -> bool {
        matches!(self, Self::Accept)
    }

    /// The rejection reason as the 0.3.0 `filtered` key, or `None` when
    /// accepted.
    pub const fn reason(self) -> Option<GateReason> {
        match self {
            Self::Accept => None,
            Self::Reject(reason) => Some(reason),
        }
    }
}

/// Stable 0.3.0 rejection reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GateReason {
    /// Missing or malformed `owner/repo`.
    InvalidName,
    /// `created_at` is missing or not parseable.
    UnknownCreatedAt,
    /// Older than the `since_days` cutoff.
    TooOld,
    /// Older than the explicit `created_after` bound.
    CreatedAfter,
    /// At or newer than the explicit `created_before` bound.
    CreatedBefore,
    /// Above `max_stars`.
    TooManyStars,
    /// Below `min_stars`.
    TooFewStars,
    /// Above `max_forks`.
    TooManyForks,
    /// Below `min_forks`.
    TooFewForks,
    /// A fork while forks are not allowed.
    Fork,
    /// Not a fork while `only_fork` is set.
    NotFork,
    /// Owner is in `exclude_owners`.
    ExcludedOwner,
    /// Repository is in `exclude_repos`.
    ExcludedRepo,
    /// Smaller than `min_size_kb`.
    TooSmall,
    /// Larger than `max_size_kb`.
    TooLarge,
    /// Primary language is not accepted.
    Language,
    /// No accepted topic.
    Topic,
    /// The repository has no clone URL.
    MissingCloneUrl,
    /// The owner already reached `max_repos_per_owner`.
    OwnerCap,
}

impl GateReason {
    /// The stable string used by 0.3.0's `health["filtered"]`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidName => "invalid_name",
            Self::UnknownCreatedAt => "unknown_created_at",
            Self::TooOld => "too_old",
            Self::CreatedAfter => "created_after",
            Self::CreatedBefore => "created_before",
            Self::TooManyStars => "too_many_stars",
            Self::TooFewStars => "too_few_stars",
            Self::TooManyForks => "too_many_forks",
            Self::TooFewForks => "too_few_forks",
            Self::Fork => "fork",
            Self::NotFork => "not_fork",
            Self::ExcludedOwner => "excluded_owner",
            Self::ExcludedRepo => "excluded_repo",
            Self::TooSmall => "too_small",
            Self::TooLarge => "too_large",
            Self::Language => "language",
            Self::Topic => "topic",
            Self::MissingCloneUrl => "missing_clone_url",
            Self::OwnerCap => "owner_cap",
        }
    }
}

impl std::fmt::Display for GateReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Stateful repository gate.
///
/// The only mutable state is the accepted-repository count per owner, which is
/// why [`RepoGate::evaluate`] takes `&mut self`. The constructor parses the
/// optional creation bounds once so a malformed bound fails before any request
/// is sent.
#[derive(Debug)]
pub struct RepoGate {
    config: GateConfig,
    now: DateTime<Utc>,
    created_after: Option<DateTime<Utc>>,
    created_before: Option<DateTime<Utc>>,
    languages: HashSet<String>,
    topics: HashSet<String>,
    exclude_owners: HashSet<String>,
    exclude_repos: HashSet<String>,
    owner_counts: BTreeMap<String, u32>,
}

impl RepoGate {
    /// Build a gate whose cutoff is relative to the current UTC time.
    pub fn new(config: GateConfig) -> Result<Self, DiscoverError> {
        Self::with_now(config, Utc::now())
    }

    /// Build a gate with an explicit `now`, for deterministic tests.
    pub fn with_now(config: GateConfig, now: DateTime<Utc>) -> Result<Self, DiscoverError> {
        let created_after = parse_bound(&config.created_after, "created_after")?;
        let created_before = parse_bound(&config.created_before, "created_before")?;
        let languages = lower_set(&config.languages);
        let topics = lower_set(&config.topics);
        let exclude_owners = lower_set(&config.exclude_owners);
        let exclude_repos = lower_set(&config.exclude_repos);
        Ok(Self {
            config,
            now,
            created_after,
            created_before,
            languages,
            topics,
            exclude_owners,
            exclude_repos,
            owner_counts: BTreeMap::new(),
        })
    }

    /// The effective configuration.
    pub fn config(&self) -> &GateConfig {
        &self.config
    }

    /// The creation cutoff derived from `since_days`.
    pub fn cutoff(&self) -> DateTime<Utc> {
        self.now - TimeDelta::days(i64::from(self.config.since_days))
    }

    /// Accepted repository count for `owner` (case-insensitive).
    pub fn owner_count(&self, owner: &str) -> u32 {
        self.owner_counts
            .get(&owner.to_lowercase())
            .copied()
            .unwrap_or(0)
    }

    /// Raise the owner cap. Returns true when the effective cap changed.
    pub fn raise_owner_cap(&mut self, cap: u32) -> bool {
        if cap <= self.config.max_repos_per_owner {
            return false;
        }
        self.config.max_repos_per_owner = cap;
        true
    }

    /// Raise the star/fork ceilings. Limits are never lowered.
    pub fn relax_popularity(&mut self, max_stars: u32, max_forks: u32) -> bool {
        let mut changed = false;
        if max_stars > self.config.max_stars {
            self.config.max_stars = max_stars;
            changed = true;
        }
        if max_forks > self.config.max_forks {
            self.config.max_forks = max_forks;
            changed = true;
        }
        changed
    }

    /// Widen the created-at window by one rung. Returns the new day count or 0.
    pub fn widen_window(&mut self, step_days: u32, max_since_days: u32) -> u32 {
        let target = self
            .config
            .since_days
            .saturating_add(step_days.max(1))
            .min(max_since_days.max(1));
        if target <= self.config.since_days {
            return 0;
        }
        self.config.since_days = target;
        target
    }

    /// Evaluate one repository.
    ///
    /// An accepted repository increments its owner's counter; a rejected one
    /// leaves every counter unchanged.
    pub fn evaluate(&mut self, repo: &RepoInfo) -> GateDecision {
        let Some((owner, name)) = repo.full_name.split_once('/') else {
            return reject(GateReason::InvalidName);
        };
        if owner.is_empty() || name.is_empty() {
            return reject(GateReason::InvalidName);
        }
        let Some(created) = parse_timestamp(&repo.created_at) else {
            return reject(GateReason::UnknownCreatedAt);
        };
        if created < self.cutoff() {
            return reject(GateReason::TooOld);
        }
        if self.created_after.is_some_and(|after| created < after) {
            return reject(GateReason::CreatedAfter);
        }
        if self.created_before.is_some_and(|before| created >= before) {
            return reject(GateReason::CreatedBefore);
        }
        if repo.stars > u64::from(self.config.max_stars) {
            return reject(GateReason::TooManyStars);
        }
        if repo.stars < u64::from(self.config.min_stars) {
            return reject(GateReason::TooFewStars);
        }
        if repo.forks > u64::from(self.config.max_forks) {
            return reject(GateReason::TooManyForks);
        }
        if repo.forks < u64::from(self.config.min_forks) {
            return reject(GateReason::TooFewForks);
        }
        if repo.fork && !self.config.allow_fork && !self.config.only_fork {
            return reject(GateReason::Fork);
        }
        if self.config.only_fork && !repo.fork {
            return reject(GateReason::NotFork);
        }
        let owner_key = owner.to_lowercase();
        if self.exclude_owners.contains(&owner_key) {
            return reject(GateReason::ExcludedOwner);
        }
        if self.exclude_repos.contains(&repo.full_name.to_lowercase()) {
            return reject(GateReason::ExcludedRepo);
        }
        if self.config.min_size_kb > 0 || self.config.max_size_kb > 0 {
            if repo.size_kb > 0 && repo.size_kb < self.config.min_size_kb {
                return reject(GateReason::TooSmall);
            }
            if repo.size_kb > 0
                && self.config.max_size_kb > 0
                && repo.size_kb > self.config.max_size_kb
            {
                return reject(GateReason::TooLarge);
            }
        }
        if !self.languages.is_empty() {
            let languages = repo_languages(repo);
            if !languages.is_empty() && languages.is_disjoint(&self.languages) {
                return reject(GateReason::Language);
            }
        }
        if !self.topics.is_empty() {
            let topics = repo_topics(repo);
            if !topics.is_empty() && topics.is_disjoint(&self.topics) {
                return reject(GateReason::Topic);
            }
        }
        if repo.clone_url.is_empty() {
            return reject(GateReason::MissingCloneUrl);
        }
        if self.config.max_repos_per_owner > 0 {
            let accepted = self.owner_counts.get(&owner_key).copied().unwrap_or(0);
            if accepted >= self.config.max_repos_per_owner {
                return reject(GateReason::OwnerCap);
            }
        }
        self.owner_counts
            .entry(owner_key)
            .and_modify(|count| *count += 1)
            .or_insert(1);
        GateDecision::Accept
    }
}

/// Parse a Gitee timestamp into UTC.
///
/// Accepted forms, matching 0.3.0's `_parse_datetime` plus ISO-8601 CLI
/// bounds: `%Y/%m/%d %H:%M:%S`, `%Y-%m-%d %H:%M:%S`, RFC 3339, an ISO
/// timestamp with an explicit offset and an ISO date. Values without an
/// explicit offset are interpreted as China Standard Time.
pub fn parse_timestamp(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%d %H:%M:%S%.f%:z"] {
        if let Ok(parsed) = DateTime::parse_from_str(value, format) {
            return Some(parsed.with_timezone(&Utc));
        }
    }
    for format in [
        "%Y/%m/%d %H:%M:%S",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
    ] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(value, format) {
            return gitee_utc(naive);
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(value, "%Y-%m-%d") {
        return date.and_hms_opt(0, 0, 0).and_then(gitee_utc);
    }
    None
}

fn parse_bound(value: &str, field: &str) -> Result<Option<DateTime<Utc>>, DiscoverError> {
    if value.trim().is_empty() {
        return Ok(None);
    }
    parse_timestamp(value).map(Some).ok_or_else(|| {
        DiscoverError::InvalidConfig(format!("{field} is not a valid timestamp: {value:?}"))
    })
}

fn gitee_utc(naive: NaiveDateTime) -> Option<DateTime<Utc>> {
    let offset = FixedOffset::east_opt(GITEE_OFFSET_SECONDS)?;
    offset
        .from_local_datetime(&naive)
        .single()
        .map(|timestamp| timestamp.with_timezone(&Utc))
}

fn reject(reason: GateReason) -> GateDecision {
    GateDecision::Reject(reason)
}

fn lower_set(values: &[String]) -> HashSet<String> {
    values
        .iter()
        .map(|value| value.trim().to_lowercase())
        .filter(|value| !value.is_empty())
        .collect()
}

fn repo_languages(repo: &RepoInfo) -> HashSet<String> {
    let mut languages = HashSet::new();
    if let Some(value) = repo.metadata.get("langs") {
        collect_strings(value, &mut languages);
    }
    if languages.is_empty()
        && let Some(value) = repo.metadata.get("language")
    {
        collect_strings(value, &mut languages);
    }
    languages
}

fn repo_topics(repo: &RepoInfo) -> HashSet<String> {
    let mut topics = HashSet::new();
    if let Some(value) = repo.metadata.get("topics") {
        collect_strings(value, &mut topics);
    }
    topics
}

fn collect_strings(value: &Value, target: &mut HashSet<String>) {
    match value {
        Value::String(text) if !text.trim().is_empty() => {
            target.insert(text.trim().to_lowercase());
        }
        Value::Array(items) => {
            for item in items {
                if let Value::String(text) = item
                    && !text.trim().is_empty()
                {
                    target.insert(text.trim().to_lowercase());
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn repo() -> RepoInfo {
        let mut repo = RepoInfo::new("acme/leak");
        repo.created_at = "2026-12-01T00:00:00+08:00".to_owned();
        repo.stars = 1;
        repo.size_kb = 10;
        let _ = repo
            .metadata
            .insert("language".to_owned(), Value::String("Rust".to_owned()));
        repo
    }

    fn set_topics(repo: &mut RepoInfo) {
        let _ = repo
            .metadata
            .insert("topics".to_owned(), serde_json::json!(["ai"]));
    }

    fn gate(config: GateConfig) -> RepoGate {
        let now = Utc.with_ymd_and_hms(2026, 12, 6, 0, 0, 0).unwrap();
        RepoGate::with_now(config, now).unwrap()
    }

    #[test]
    fn parses_gitee_timestamps() {
        let expected = Utc.with_ymd_and_hms(2026, 11, 1, 2, 0, 0).unwrap();
        assert_eq!(parse_timestamp("2026-11-01 10:00:00"), Some(expected));
        assert_eq!(parse_timestamp("2026/11/01 10:00:00"), Some(expected));
        assert_eq!(parse_timestamp("2026-11-01T10:00:00+08:00"), Some(expected));
        assert_eq!(
            parse_timestamp("2026-11-01"),
            parse_timestamp("2026-11-01 00:00:00")
        );
        assert_eq!(parse_timestamp("not a date"), None);
    }

    #[test]
    fn accepts_a_recent_small_repo() {
        let mut gate = gate(GateConfig::default());
        assert_eq!(gate.evaluate(&repo()), GateDecision::Accept);
        assert_eq!(gate.owner_count("ACME"), 1);
    }

    #[test]
    fn rejects_each_condition() {
        type GateCase = (GateConfig, fn(&mut RepoInfo), GateReason);
        let cases: Vec<GateCase> = vec![
            (
                GateConfig {
                    since_days: 1,
                    ..GateConfig::default()
                },
                |_repo| {},
                GateReason::TooOld,
            ),
            (
                GateConfig {
                    created_after: "2026-12-02".to_owned(),
                    ..GateConfig::default()
                },
                |_repo| {},
                GateReason::CreatedAfter,
            ),
            (
                GateConfig {
                    created_before: "2026-12-01".to_owned(),
                    ..GateConfig::default()
                },
                |_repo| {},
                GateReason::CreatedBefore,
            ),
            (
                GateConfig {
                    max_stars: 0,
                    ..GateConfig::default()
                },
                |_repo| {},
                GateReason::TooManyStars,
            ),
            (
                GateConfig {
                    min_stars: 2,
                    ..GateConfig::default()
                },
                |_repo| {},
                GateReason::TooFewStars,
            ),
            (
                GateConfig {
                    max_forks: 0,
                    ..GateConfig::default()
                },
                |repo| repo.forks = 1,
                GateReason::TooManyForks,
            ),
            (
                GateConfig {
                    min_forks: 1,
                    ..GateConfig::default()
                },
                |_repo| {},
                GateReason::TooFewForks,
            ),
            (
                GateConfig::default(),
                |repo| repo.fork = true,
                GateReason::Fork,
            ),
            (
                GateConfig {
                    only_fork: true,
                    ..GateConfig::default()
                },
                |_repo| {},
                GateReason::NotFork,
            ),
            (
                GateConfig {
                    exclude_owners: vec!["AcMe".to_owned()],
                    ..GateConfig::default()
                },
                |_repo| {},
                GateReason::ExcludedOwner,
            ),
            (
                GateConfig {
                    exclude_repos: vec!["ACME/LEAK".to_owned()],
                    ..GateConfig::default()
                },
                |_repo| {},
                GateReason::ExcludedRepo,
            ),
            (
                GateConfig {
                    min_size_kb: 20,
                    ..GateConfig::default()
                },
                |_repo| {},
                GateReason::TooSmall,
            ),
            (
                GateConfig {
                    max_size_kb: 5,
                    ..GateConfig::default()
                },
                |_repo| {},
                GateReason::TooLarge,
            ),
            (
                GateConfig {
                    languages: vec!["Python".to_owned()],
                    ..GateConfig::default()
                },
                |_repo| {},
                GateReason::Language,
            ),
            (
                GateConfig {
                    topics: vec!["secrets".to_owned()],
                    ..GateConfig::default()
                },
                set_topics,
                GateReason::Topic,
            ),
            (
                GateConfig::default(),
                |repo| repo.clone_url.clear(),
                GateReason::MissingCloneUrl,
            ),
            (
                GateConfig {
                    ..GateConfig::default()
                },
                |repo| repo.created_at.clear(),
                GateReason::UnknownCreatedAt,
            ),
        ];
        for (config, mutate, reason) in cases {
            let mut gate = gate(config);
            let mut repo = repo();
            mutate(&mut repo);
            assert_eq!(
                gate.evaluate(&repo),
                GateDecision::Reject(reason),
                "{reason}"
            );
        }
    }

    #[test]
    fn owner_cap_is_per_owner_and_case_insensitive() {
        let mut gate = gate(GateConfig {
            max_repos_per_owner: 1,
            ..GateConfig::default()
        });
        let mut first = repo();
        first.full_name = "Acme/one".to_owned();
        let mut second = repo();
        second.full_name = "acme/two".to_owned();
        let mut other = repo();
        other.full_name = "other/three".to_owned();
        assert_eq!(gate.evaluate(&first), GateDecision::Accept);
        assert_eq!(
            gate.evaluate(&second),
            GateDecision::Reject(GateReason::OwnerCap)
        );
        assert_eq!(gate.owner_count("acme"), 1);
        assert_eq!(gate.evaluate(&other), GateDecision::Accept);
    }

    #[test]
    fn empty_language_or_topic_metadata_is_accepted() {
        let mut repo = repo();
        repo.metadata.remove("language");
        let mut gate = gate(GateConfig {
            languages: vec!["Python".to_owned()],
            topics: vec!["secrets".to_owned()],
            ..GateConfig::default()
        });
        assert_eq!(gate.evaluate(&repo), GateDecision::Accept);
    }
}
