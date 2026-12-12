//! The built-in HEAD scanner: read a shallow clone's tip tree with
//! `git ls-tree` + `git cat-file`, match the frozen 72 rules, classify and
//! assemble candidates.
//!
//! The flow mirrors `shallow_scan.ShallowHeadScanner.scan` of the 0.3.0
//! baseline after its clone step:
//!
//! 1. [`select_files`] ranks the tree's blobs (path priority, size, path),
//!    drops vendor/build/lock/binary paths and truncates at `max_files`.
//! 2. The ranked blobs are read in 100-blob chunks through one resident
//!    [`CatFile`]. Blobs sharing an object id are read once, binary content is
//!    skipped, and a total decoded-byte budget bounds the work.
//! 3. Text is decoded lossily and matched with [`RuleSet::scan_text`]; each hit
//!    is classified with [`classify_candidate`] and turned into a
//!    [`Candidate`].
//! 4. Per file, candidates are deduplicated by
//!    `(raw_key, path, line, blob_oid)` keeping the highest confidence and
//!    merging reason codes, then sorted by line and confidence.
//! 5. [`akc_core::models::ScanStats`] records blob, byte and candidate counters;
//!    budget or `max_files` truncation becomes a run-level
//!    [`PartialReason`] and never a repository status.
//!
//! # Deliberate differences from 0.3.0
//!
//! * Every blob is read through the resident `cat-file` process, so a
//!   repository with thousands of eligible files does not pay one process per
//!   chunk as `subprocess.run` did.
//! * The line start index is built once per file instead of once per match.
//! * A fatal `git`/`cat-file` failure returns [`ScanError`] instead of a
//!   `RepoScanResult` carrying `error`: the caller marks the repository failed.
//!   Candidates found before the failure are not returned, which is the only
//!   behavioural difference from the baseline.
//! * `blob_skip_reasons` is populated (0.3.0 only filled it for API-mode tree
//!   truncation), so skip accounting is observable.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use akc_classify::{
    FakeFilterConfig, classify_candidate, infer_provider_from_key, verdict_to_legacy,
};
use akc_core::models::{Candidate, RepoInfo, ScanStats};
use akc_core::{fingerprint, mask_key};
use akc_git::{
    CacheTier, CachedRepo, CatFile, CloneOptions, GitCache, GitError, TreeEntry, list_tree,
};
use akc_gitee::GiteeError;
use akc_rules::{CONTEXT_WINDOW, RuleError, RuleMatch, RuleSet};

use crate::select::{SelectedFile, SkipReason, select_files};
use crate::{HeadConfig, LineIndex, is_probably_text};

/// `scope` written to every built-in HEAD candidate.
pub const SCOPE_HEAD: &str = "head";

/// Default `repo_source` for candidates produced by keyword discovery.
///
/// Keyword discovery is the only discovery channel (DESIGN §5.1), so the scan
/// layer labels candidates `keyword` unless the caller overrides it.
pub const REPO_SOURCE_KEYWORD: &str = "keyword";

/// Blobs requested per `cat-file` batch; the 0.3.0 `shallow_scan.py` chunk.
const READ_CHUNK: usize = 100;

/// Lower clamp applied to the configured minimum confidence (0.3.0 clamps).
const MIN_CONFIDENCE_FLOOR: f64 = 0.0;
/// Upper clamp applied to the configured minimum confidence.
const MIN_CONFIDENCE_CEILING: f64 = 1.0;

/// Why a run-level scan is partial.
///
/// `partial` is never written to a repository status (DESIGN §6.3 invariant 6);
/// the caller records it on the run. The strings are stable for `summary.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PartialReason {
    /// The ranked file list exceeded the applicable file cap.
    ///
    /// Built-in mode uses [`HeadConfig::max_files`]; API mode uses
    /// [`crate::scan_api::API_MAX_FILES`] instead.
    MaxFiles,
    /// The decoded byte budget in [`HeadConfig::max_total_bytes`] ran out.
    TotalBytes,
    /// The Gitee tree API returned a truncated listing.
    ///
    /// Only the API-mode scanner can produce this: the recursive tree was cut
    /// short, so the listed blobs are all that was inspected and the run must
    /// not be reported as complete coverage (DESIGN §5.2).
    TreeTruncated,
    /// At least one selected blob could not be read.
    ReadError,
}

impl PartialReason {
    /// Stable string recorded on the run.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MaxFiles => "max_files",
            Self::TotalBytes => "total_bytes",
            Self::TreeTruncated => "tree_truncated",
            Self::ReadError => "read_error",
        }
    }
}

impl std::fmt::Display for PartialReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Errors produced while scanning one repository's HEAD.
#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    /// A git invocation or the resident `cat-file` process failed.
    #[error(transparent)]
    Git(#[from] GitError),

    /// The frozen rule set could not be loaded.
    #[error(transparent)]
    Rules(#[from] RuleError),

    /// A Gitee tree or blob request failed in API mode.
    ///
    /// Per-blob failures are counted as [`SkipReason::ReadError`] and do not
    /// abort the repository; only a failed tree listing reaches this variant.
    #[error(transparent)]
    Api(#[from] GiteeError),

    /// The cache handed to [`HeadScanner::scan_cached`] is the wrong tier.
    #[error("the cache at {path} is the {tier} tier; a built-in HEAD scan needs the head tier")]
    NotHeadTier {
        /// Cache directory that was inspected.
        path: PathBuf,
        /// Tier the directory actually belongs to.
        tier: CacheTier,
    },
}

/// Identity of the repository being scanned.
///
/// `repo` carries the Gitee name and the metadata discovery recorded (for
/// example `discovery_query`); `repo_source` and `discovery_query` are the two
/// candidate fields the scanner cannot derive from the tree itself.
#[derive(Debug, Clone, PartialEq)]
pub struct HeadScanRequest {
    /// Repository metadata, including `clone_url` and discovery metadata.
    pub repo: RepoInfo,
    /// Discovery source written to `Candidate::repo_source`.
    pub repo_source: String,
    /// Explicit discovery query override; empty falls back to repository
    /// metadata.
    pub discovery_query: String,
}

impl HeadScanRequest {
    /// A keyword-discovered request for `repo`.
    pub fn new(repo: RepoInfo) -> Self {
        Self {
            repo,
            repo_source: REPO_SOURCE_KEYWORD.to_owned(),
            discovery_query: String::new(),
        }
    }

    /// Replace the discovery source recorded on candidates.
    #[must_use]
    pub fn with_repo_source(mut self, source: impl Into<String>) -> Self {
        self.repo_source = source.into();
        self
    }

    /// Replace the discovery query recorded on candidates.
    #[must_use]
    pub fn with_discovery_query(mut self, query: impl Into<String>) -> Self {
        self.discovery_query = query.into();
        self
    }

    /// The discovery query to record: the override when set, else the
    /// repository's `discovery_query` metadata (0.3.0 pipeline behaviour).
    pub fn resolved_discovery_query(&self) -> String {
        if !self.discovery_query.is_empty() {
            return self.discovery_query.clone();
        }
        self.repo
            .metadata_str("discovery_query")
            .unwrap_or_default()
            .to_owned()
    }
}

/// Outcome of scanning one repository's HEAD.
#[derive(Debug, Clone)]
pub struct HeadScanResult {
    /// Repository that was scanned.
    pub repo: RepoInfo,
    /// Every candidate, dropped ones included (the 0.3.0 `findings` list).
    pub findings: Vec<Candidate>,
    /// Blob, byte and candidate counters for this repository.
    pub stats: ScanStats,
    /// Run-level partial reasons; empty when the scan saw every selected blob.
    pub partial_reasons: Vec<PartialReason>,
    /// Whether the repository is above [`HeadConfig::large_repo_files`].
    ///
    /// Kingfisher HEAD detection is skipped for large repositories in
    /// `large_repo_mode=builtin` (DESIGN §5.2); a built-in scan is unaffected.
    pub is_large_repo: bool,
    /// Wall-clock time spent scanning (excluding the clone).
    pub duration: Duration,
}

impl HeadScanResult {
    /// Whether at least one run-level partial reason applies.
    pub fn is_partial(&self) -> bool {
        !self.partial_reasons.is_empty()
    }

    /// Candidates that survived candidate policy, in scan order.
    pub fn survivors(&self) -> impl Iterator<Item = &Candidate> {
        self.findings
            .iter()
            .filter(|candidate| !candidate.is_dropped())
    }
}

/// Built-in HEAD scanner over one prepared repository.
///
/// The type owns the frozen [`RuleSet`] and the classification settings, so one
/// instance scans any number of repositories; the actual repository is passed
/// per call. Cloning belongs to the caller (or [`HeadScanner::scan_repo`]) so
/// the pipeline can overlap IO and CPU exactly like the design requires.
pub struct HeadScanner {
    config: HeadConfig,
    rules: RuleSet,
    fake_config: FakeFilterConfig,
    pepper: Option<String>,
    canary_keys: BTreeSet<String>,
    min_confidence: f64,
}

impl std::fmt::Debug for HeadScanner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HeadScanner")
            .field("config", &self.config)
            .field("rules", &self.rules.len())
            .field("pepper", &self.pepper.as_ref().map(|_| "<redacted>"))
            .field("canary_keys", &self.canary_keys.len())
            .field("min_confidence", &self.min_confidence)
            .finish()
    }
}

impl HeadScanner {
    /// Build a scanner with the frozen 72 rules and 0.3.0 defaults.
    pub fn new(config: HeadConfig) -> Result<Self, ScanError> {
        Ok(Self::from_rules(config, RuleSet::load_default()?))
    }

    /// Build a scanner around an already loaded rule set (tests, custom rules).
    pub fn from_rules(config: HeadConfig, rules: RuleSet) -> Self {
        Self {
            config,
            rules,
            fake_config: FakeFilterConfig::default(),
            pepper: None,
            canary_keys: BTreeSet::new(),
            min_confidence: 0.0,
        }
    }

    /// The selection/reading configuration.
    pub fn config(&self) -> &HeadConfig {
        &self.config
    }

    /// The loaded rule set.
    pub fn rules(&self) -> &RuleSet {
        &self.rules
    }

    /// Replace the fake-filter configuration.
    #[must_use]
    pub fn with_fake_config(mut self, fake_config: FakeFilterConfig) -> Self {
        self.fake_config = fake_config;
        self
    }

    /// Set the pepper used for candidate fingerprints (`None` = dev pepper).
    #[must_use]
    pub fn with_pepper(mut self, pepper: Option<String>) -> Self {
        self.pepper = pepper;
        self
    }

    /// Plant canary keys; matches are flagged `is_canary`.
    #[must_use]
    pub fn with_canary_keys<I, S>(mut self, canary_keys: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.canary_keys = canary_keys.into_iter().map(Into::into).collect();
        self
    }

    /// Apply the 0.3.0 `--min-confidence` downgrade, clamped to `0.0..=1.0`.
    #[must_use]
    pub fn with_min_confidence(mut self, min_confidence: f64) -> Self {
        self.min_confidence = min_confidence.clamp(MIN_CONFIDENCE_FLOOR, MIN_CONFIDENCE_CEILING);
        self
    }

    /// Ensure the `head` cache for `request.repo`, then scan it.
    ///
    /// The clone is `--depth 1 --single-branch --no-checkout`; the working tree
    /// is never materialised because `ls-tree` and `cat-file` read the object
    /// database directly.
    pub fn scan_repo(
        &self,
        cache: &GitCache,
        request: &HeadScanRequest,
        options: &CloneOptions,
    ) -> Result<HeadScanResult, ScanError> {
        let cached = cache.ensure_repo(CacheTier::Head, &request.repo, options)?;
        self.scan_cached(&cached, request)
    }

    /// Scan a repository that already owns the `head` cache tier.
    pub fn scan_cached(
        &self,
        cached: &CachedRepo,
        request: &HeadScanRequest,
    ) -> Result<HeadScanResult, ScanError> {
        if cached.tier() != CacheTier::Head {
            return Err(ScanError::NotHeadTier {
                path: cached.path().to_path_buf(),
                tier: cached.tier(),
            });
        }
        self.scan_dir(cached.path(), request)
    }

    /// Scan any repository directory whose `HEAD` ref is the target tree.
    ///
    /// Used by [`HeadScanner::scan_cached`] and by tests; the directory may be
    /// a shallow cache or an ordinary checkout.
    pub fn scan_dir(
        &self,
        repo_dir: &Path,
        request: &HeadScanRequest,
    ) -> Result<HeadScanResult, ScanError> {
        let started = Instant::now();
        let entries = list_tree(repo_dir, "HEAD")?;
        self.scan_entries(repo_dir, &entries, request, started)
    }

    fn scan_entries(
        &self,
        repo_dir: &Path,
        entries: &[TreeEntry],
        request: &HeadScanRequest,
        started: Instant,
    ) -> Result<HeadScanResult, ScanError> {
        let selection = select_files(entries, &self.config);
        let mut accumulator = self.new_accumulator(selection.blobs_total);
        for (reason, amount) in &selection.skipped {
            accumulator.record_skips(*reason, *amount);
        }
        if selection.truncated {
            accumulator.mark_partial(PartialReason::MaxFiles);
        }

        let mut seen_oids: HashSet<&str> = HashSet::new();
        let mut cat_file = if selection.files.is_empty() {
            None
        } else {
            Some(CatFile::open(repo_dir)?)
        };

        let mut offset = 0;
        while offset < selection.files.len() {
            let end = (offset + READ_CHUNK).min(selection.files.len());
            if self.config.max_total_bytes > 0
                && accumulator.total_bytes >= self.config.max_total_bytes
            {
                // 0.3.0 checks the budget once per chunk before reading it, then
                // also per blob; both paths must count every unread file.
                let remaining = (selection.files.len() - offset) as u64;
                accumulator.record_skips(SkipReason::TotalBytes, remaining);
                accumulator.mark_partial(PartialReason::TotalBytes);
                break;
            }
            let mut wanted: Vec<&SelectedFile> = Vec::with_capacity(end - offset);
            for file in &selection.files[offset..end] {
                if !seen_oids.insert(file.oid.as_str()) {
                    accumulator.record_skips(SkipReason::DuplicateOid, 1);
                    continue;
                }
                wanted.push(file);
            }
            offset = end;
            if wanted.is_empty() {
                continue;
            }
            if let Some(cat_file) = cat_file.as_mut() {
                let unread_after_chunk = selection.files.len() - end;
                if !self.read_chunk(cat_file, &wanted, request, &mut accumulator)? {
                    // The resident reader stopped answering; account for the
                    // files that were never read rather than failing the repo.
                    accumulator.record_skips(SkipReason::ReadError, unread_after_chunk as u64);
                    accumulator.mark_partial(PartialReason::ReadError);
                    break;
                }
            }
        }

        Ok(self.finish_result(accumulator, request, started))
    }

    /// Start the counters of one repository scan.
    pub(crate) fn new_accumulator(&self, blobs_total: u64) -> Accumulator {
        let mut accumulator = Accumulator::default();
        accumulator.stats.repos_scanned = 1;
        accumulator.stats.canary_expected = self.canary_keys.len() as u64;
        accumulator.stats.blobs_total = blobs_total;
        accumulator.timing = ScanTiming::from_env();
        accumulator
    }

    /// Test one decoded blob and, when it is scannable text, add its matches.
    ///
    /// This is the shared per-blob policy of both HEAD acquisition modes: the
    /// decoded-size cap, the binary check, the total byte budget, lossy UTF-8
    /// decoding, rule matching, classification and statistics. A blob rejected
    /// by the budget marks the run partial; every other skip is ordinary.
    pub(crate) fn consume_blob(
        &self,
        config: &HeadConfig,
        accumulator: &mut Accumulator,
        path: &str,
        blob_oid: &str,
        data: &[u8],
        request: &HeadScanRequest,
    ) {
        let size = data.len() as u64;
        if size > config.max_file_bytes {
            accumulator.record_skips(SkipReason::FileSize, 1);
            return;
        }
        let text_check_started = Instant::now();
        if !is_probably_text(data) {
            accumulator.timing.text_check += text_check_started.elapsed();
            accumulator.record_skips(SkipReason::BinaryContent, 1);
            return;
        }
        accumulator.timing.text_check += text_check_started.elapsed();
        if config.max_total_bytes > 0
            && accumulator.total_bytes.saturating_add(size) > config.max_total_bytes
        {
            accumulator.record_skips(SkipReason::TotalBytes, 1);
            accumulator.mark_partial(PartialReason::TotalBytes);
            return;
        }
        accumulator.total_bytes += size;
        accumulator.stats.blobs_scanned += 1;
        accumulator.stats.bytes_scanned += size;
        accumulator.timing.files += 1;

        let decode_started = Instant::now();
        let text = String::from_utf8_lossy(data);
        accumulator.timing.decode += decode_started.elapsed();
        let candidates = self.scan_text(&text, path, blob_oid, request, &mut accumulator.timing);
        for candidate in &candidates {
            accumulator.stats.record(candidate, candidate.is_canary);
        }
        accumulator.findings.extend(candidates);
    }

    /// Turn the accumulated counters into one repository result.
    pub(crate) fn finish_result(
        &self,
        accumulator: Accumulator,
        request: &HeadScanRequest,
        started: Instant,
    ) -> HeadScanResult {
        let is_large_repo = self.config.is_large_repo(accumulator.stats.blobs_total);
        accumulator
            .timing
            .report(started.elapsed(), accumulator.stats.bytes_scanned);
        tracing::debug!(
            repo = %request.repo.full_name,
            blobs_total = accumulator.stats.blobs_total,
            blobs_scanned = accumulator.stats.blobs_scanned,
            blobs_skipped = accumulator.stats.blobs_skipped,
            bytes = accumulator.stats.bytes_scanned,
            findings = accumulator.findings.len(),
            partial = ?accumulator.partial_reasons,
            "head scan finished"
        );
        HeadScanResult {
            repo: request.repo.clone(),
            findings: accumulator.findings,
            stats: accumulator.stats,
            partial_reasons: accumulator.partial_reasons,
            is_large_repo,
            duration: started.elapsed(),
        }
    }

    /// Stream one chunk of blobs and turn each text blob into candidates.
    ///
    /// Returns `false` when the reader stopped answering before the chunk was
    /// consumed; the caller then accounts for the unread files and stops.
    fn read_chunk(
        &self,
        cat_file: &mut CatFile,
        wanted: &[&SelectedFile],
        request: &HeadScanRequest,
        accumulator: &mut Accumulator,
    ) -> Result<bool, ScanError> {
        let mut stream = cat_file.iter_blobs(wanted.iter().map(|file| file.oid.as_str()))?;
        for (position, file) in wanted.iter().enumerate() {
            let read_started = Instant::now();
            let next = stream.next();
            accumulator.timing.read += read_started.elapsed();
            let blob = match next {
                Some(Ok(blob)) => blob,
                Some(Err(error)) => match error {
                    // The process stays synchronised after these; only this blob
                    // is lost. 0.3.0 counted an API fetch failure the same way.
                    GitError::ObjectMissing { .. }
                    | GitError::NotBlob { .. }
                    | GitError::BlobTooLarge { .. } => {
                        accumulator.record_skips(SkipReason::ReadError, 1);
                        accumulator.mark_partial(PartialReason::ReadError);
                        continue;
                    }
                    fatal => return Err(fatal.into()),
                },
                None => {
                    accumulator
                        .record_skips(SkipReason::ReadError, (wanted.len() - position) as u64);
                    accumulator.mark_partial(PartialReason::ReadError);
                    return Ok(false);
                }
            };
            self.consume_blob(
                &self.config,
                accumulator,
                &file.path,
                &blob.oid,
                &blob.data,
                request,
            );
        }
        Ok(true)
    }

    /// Match and classify one decoded file's text.
    fn scan_text(
        &self,
        text: &str,
        path: &str,
        blob_oid: &str,
        request: &HeadScanRequest,
        timing: &mut ScanTiming,
    ) -> Vec<Candidate> {
        let rules_started = Instant::now();
        let matches = self.rules.scan_text(text, path);
        timing.rules += rules_started.elapsed();
        if matches.is_empty() {
            return Vec::new();
        }
        let assemble_started = Instant::now();
        let line_index = LineIndex::new(text);
        let mut candidates: Vec<Candidate> = matches
            .iter()
            .map(|hit| self.build_candidate(hit, text, &line_index, path, blob_oid, request))
            .collect();
        candidates = deduplicate(candidates);
        candidates.sort_by(|left, right| {
            left.line.cmp(&right.line).then_with(|| {
                right
                    .confidence
                    .partial_cmp(&left.confidence)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
        });

        // 0.3.0 masks the longest raw key first so a shorter key can never break
        // a longer one before it is replaced.
        let unique: BTreeSet<&str> = matches
            .iter()
            .map(|hit| hit.raw_key.as_str())
            .filter(|raw_key| !raw_key.is_empty())
            .collect();
        let mut raw_keys: Vec<&str> = unique.into_iter().collect();
        raw_keys.sort_by_key(|raw_key| std::cmp::Reverse(raw_key.len()));
        for candidate in &mut candidates {
            candidate.redacted_line_text = redact(&candidate.line_text, &raw_keys);
        }
        timing.assemble += assemble_started.elapsed();
        candidates
    }

    fn build_candidate(
        &self,
        hit: &RuleMatch,
        text: &str,
        line_index: &LineIndex,
        path: &str,
        blob_oid: &str,
        request: &HeadScanRequest,
    ) -> Candidate {
        let line_text = line_index.line_text(text, hit.start);
        let context = classification_context(text, path, hit.start, hit.end);
        let inferred = infer_provider_from_key(&hit.raw_key);
        let provider = if inferred.is_empty() {
            hit.provider.clone()
        } else {
            inferred.to_owned()
        };
        let mut policy = classify_candidate(
            &hit.raw_key,
            path,
            line_text,
            &context,
            &provider,
            &self.fake_config,
        );
        let confidence = verdict_to_legacy(&policy, path).adjusted_confidence(hit.confidence);
        policy.apply_min_confidence(confidence, self.min_confidence);
        let verdict = verdict_to_legacy(&policy, path);
        Candidate {
            repo: request.repo.full_name.clone(),
            repo_source: request.repo_source.clone(),
            provider,
            key_type: hit.key_type.clone(),
            raw_key: hit.raw_key.clone(),
            fingerprint: fingerprint(&hit.raw_key, self.pepper.as_deref()),
            path: path.to_owned(),
            line: line_index.line_number(hit.start),
            line_text: line_text.to_owned(),
            redacted_line_text: String::new(),
            scope: SCOPE_HEAD.to_owned(),
            blob_oid: blob_oid.to_owned(),
            confidence,
            status: verdict.status.as_str().to_owned(),
            reasons: verdict.reasons,
            match_reason: hit.match_reason.clone(),
            is_canary: self.canary_keys.contains(&hit.raw_key),
            candidate_class: policy.candidate_class.as_str().to_owned(),
            key_verdict: policy.key_verdict.as_str().to_owned(),
            context_class: policy.context_class.as_str().to_owned(),
            context_flags: policy.context_flags,
            candidate_reasons: policy.reasons.clone(),
            filter_version: policy.filter_version,
            discovery_query: request.resolved_discovery_query(),
            ..Candidate::default()
        }
    }
}

/// Counters accumulated while one repository is scanned.
#[derive(Debug, Default)]
pub(crate) struct Accumulator {
    pub(crate) findings: Vec<Candidate>,
    pub(crate) stats: ScanStats,
    pub(crate) partial_reasons: Vec<PartialReason>,
    pub(crate) total_bytes: u64,
    pub(crate) timing: ScanTiming,
}

/// Per-stage wall time for one repository scan, printed to stderr when the
/// `AKC_SCAN_TIMING` environment variable is set.
///
/// Diagnostic only: the numbers are never stored in a result or an artifact.
/// The stages split the head path into the parts that can regress, so a
/// performance run can say which one dominates instead of guessing.
#[derive(Debug, Default)]
pub(crate) struct ScanTiming {
    /// Whether the environment variable asked for the report.
    pub(crate) enabled: bool,
    /// Blobs whose text was fully processed.
    pub(crate) files: u64,
    /// `git cat-file` read time, including waiting for the resident process.
    pub(crate) read: Duration,
    /// `is_probably_text` time.
    pub(crate) text_check: Duration,
    /// Lossy UTF-8 decoding time.
    pub(crate) decode: Duration,
    /// `RuleSet::scan_text` (regex passes and boundary checks) time.
    pub(crate) rules: Duration,
    /// Candidate construction, classification, dedup, sort and redaction time.
    pub(crate) assemble: Duration,
}

impl ScanTiming {
    fn from_env() -> Self {
        Self {
            enabled: std::env::var_os("AKC_SCAN_TIMING").is_some(),
            ..Self::default()
        }
    }

    fn report(&self, wall: Duration, bytes: u64) {
        if !self.enabled {
            return;
        }
        let millis = |duration: Duration| duration.as_secs_f64() * 1_000.0;
        eprintln!(
            "akc-scan timing: files={} bytes={} wall={:.1}ms read={:.1}ms \
             text_check={:.1}ms decode={:.1}ms rules={:.1}ms assemble={:.1}ms",
            self.files,
            bytes,
            millis(wall),
            millis(self.read),
            millis(self.text_check),
            millis(self.decode),
            millis(self.rules),
            millis(self.assemble),
        );
    }
}

impl Accumulator {
    pub(crate) fn record_skips(&mut self, reason: SkipReason, amount: u64) {
        *self
            .stats
            .blob_skip_reasons
            .entry(reason.label())
            .or_insert(0) += amount;
        self.stats.blobs_skipped += amount;
    }

    pub(crate) fn mark_partial(&mut self, reason: PartialReason) {
        if !self.partial_reasons.contains(&reason) {
            self.partial_reasons.push(reason);
        }
    }
}

/// Collapse candidates that differ only by which rule matched.
///
/// The key is `(raw_key, path, line, blob_oid)`: the 0.3.0 `(raw_key, path,
/// line)` key plus the blob id the task requires, which also keeps two
/// identically named files apart. The highest confidence wins and the loser's
/// reason codes are merged into the winner; ties keep the earlier candidate,
/// exactly like the Python dictionary insertion order.
fn deduplicate(candidates: Vec<Candidate>) -> Vec<Candidate> {
    let mut best: Vec<Candidate> = Vec::with_capacity(candidates.len());
    let mut positions: HashMap<(String, String, u64, String), usize> = HashMap::new();
    for candidate in candidates {
        let key = (
            candidate.raw_key.clone(),
            candidate.path.clone(),
            candidate.line,
            candidate.blob_oid.clone(),
        );
        match positions.get(&key).copied() {
            Some(position) => {
                let previous = &mut best[position];
                if candidate.confidence > previous.confidence {
                    *previous = candidate;
                } else {
                    for reason in &candidate.reasons {
                        if !previous.reasons.contains(reason) {
                            previous.reasons.push(reason.clone());
                        }
                    }
                }
            }
            None => {
                positions.insert(key, best.len());
                best.push(candidate);
            }
        }
    }
    best
}

/// Replace every raw key in `line_text` with its masked form.
fn redact(line_text: &str, raw_keys: &[&str]) -> String {
    let mut redacted = line_text.to_owned();
    for raw_key in raw_keys {
        if redacted.contains(raw_key) {
            redacted = redacted.replace(raw_key, &mask_key(raw_key));
        }
    }
    redacted
}

/// Rebuild 0.3.0's classification context: `path + "\n" + text[±240]`.
///
/// [`akc_rules`] computes the same window while matching but does not expose it,
/// and the fake filter's template-reference check must see byte-identical input,
/// so the window is recomputed here with [`CONTEXT_WINDOW`] rather than guessed
/// from the line.
fn classification_context(text: &str, path: &str, start: usize, end: usize) -> String {
    let window_start = floor_char_boundary(text, start.saturating_sub(CONTEXT_WINDOW));
    let window_end = floor_char_boundary(text, end.saturating_add(CONTEXT_WINDOW).min(text.len()));
    let mut context = String::with_capacity(path.len() + 1 + (window_end - window_start));
    if !path.is_empty() {
        context.push_str(path);
        context.push('\n');
    }
    context.push_str(&text[window_start..window_end]);
    context
}

/// Largest char boundary at or before `index`.
fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    if index >= text.len() {
        return text.len();
    }
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_reason_labels_are_stable() {
        assert_eq!(PartialReason::MaxFiles.as_str(), "max_files");
        assert_eq!(PartialReason::TotalBytes.as_str(), "total_bytes");
        assert_eq!(PartialReason::TreeTruncated.as_str(), "tree_truncated");
        assert_eq!(PartialReason::ReadError.as_str(), "read_error");
        assert_eq!(PartialReason::TotalBytes.to_string(), "total_bytes");
    }

    #[test]
    fn skip_reason_labels_are_stable() {
        assert_eq!(
            SkipReason::PathDirectory("node_modules").label(),
            "path:node_modules"
        );
        assert_eq!(SkipReason::BinaryContent.label(), "content:binary");
        assert_eq!(SkipReason::MaxFiles.label(), "limit:max_files");
    }

    #[test]
    fn context_window_includes_the_path_and_clamps_to_char_boundaries() {
        let text = "密钥 sk-proj-abc";
        let key_start = text.find("sk-proj").expect("key");
        let context = classification_context(text, "a.env", key_start, text.len());
        assert_eq!(context, format!("a.env\n{text}"));
    }

    #[test]
    fn floor_boundary_walks_back_to_a_char_boundary() {
        let text = "中文";
        // Byte 1 is inside the first three-byte character.
        assert_eq!(floor_char_boundary(text, 1), 0);
        assert_eq!(floor_char_boundary(text, 3), 3);
        assert_eq!(floor_char_boundary(text, 99), text.len());
    }

    #[test]
    fn an_unreadable_selected_blob_is_partial() {
        let dir = tempfile::tempdir().expect("temp repo");
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .expect("run git init");
        assert!(status.success());
        let scanner = HeadScanner::new(HeadConfig::default()).expect("scanner");
        let entries = vec![TreeEntry {
            path: "config/settings.env".to_owned(),
            oid: "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_owned(),
            mode: 0o100644,
            size: Some(128),
            kind: akc_git::EntryKind::Blob,
        }];
        let request = HeadScanRequest::new(RepoInfo::new("owner/repo"));
        let result = scanner
            .scan_entries(dir.path(), &entries, &request, Instant::now())
            .expect("scan");
        assert_eq!(result.stats.blobs_total, 1);
        assert_eq!(result.stats.blobs_scanned, 0);
        assert_eq!(result.stats.blobs_skipped, 1);
        assert!(
            result.partial_reasons.contains(&PartialReason::ReadError),
            "a selected blob that could not be read must not claim completeness"
        );
    }
}
