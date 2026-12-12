//! Tiered clone cache: shallow `head` checkouts and complete `history` mirrors.
//!
//! The 0.3.0 scanner cloned every repository into a throw-away directory. The
//! design (O2) turns that into a two-tier cache so a repository that appears in
//! several runs, or is scanned for both HEAD and full history, is only fetched
//! once:
//!
//! * [`CacheTier::Head`] clones with `--depth 1 --single-branch --no-checkout`.
//!   Only the tip tree and its blobs exist locally, which is exactly what
//!   `ls-tree` plus `cat-file` need.
//! * [`CacheTier::History`] clones with `--mirror`, which is a bare clone of
//!   every ref and every commit.
//!
//! The tiers are physically separated (`<root>/head/...`, `<root>/history/...`)
//! and part of every cache key, so a shallow HEAD clone can never be handed to
//! the history scanner. [`GitCache::ensure`] additionally asserts
//! [`CachedRepo::is_shallow`] after cloning; a directory whose shallow marker
//! disagrees with its tier is removed and rebuilt instead of reused.

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use akc_core::models::RepoInfo;

use crate::{Git, GitError, Result};

const REMOVE_ATTEMPTS: usize = 8;
const REMOVE_RETRY_DELAY: Duration = Duration::from_millis(25);

/// Which kind of cache entry a repository needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CacheTier {
    /// Shallow, single-branch, no working tree: everything `ls-tree` and
    /// `cat-file` need for a HEAD scan.
    Head,
    /// Complete bare mirror for the full-history scanner.
    History,
}

impl CacheTier {
    /// Stable identifier used in cache paths and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            CacheTier::Head => "head",
            CacheTier::History => "history",
        }
    }
}

impl fmt::Display for CacheTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Options that influence how a repository is cloned or refreshed.
///
/// `extra_header` is a credential carrier (`http.extraHeader`). It is passed to
/// git only through the environment, so it never appears in an argv, a cache
/// path, a log line or an error message; [`Debug`] masks it as well.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct CloneOptions {
    /// Branch to clone; `None` keeps the remote default branch.
    pub branch: Option<String>,
    /// Value for `http.extraHeader`, e.g. `Authorization: Basic ...`.
    pub extra_header: Option<String>,
}

impl CloneOptions {
    /// No branch override and no extra header.
    pub fn new() -> Self {
        Self::default()
    }

    /// Clone `branch` instead of the remote default branch.
    #[must_use]
    pub fn with_branch(mut self, branch: impl Into<String>) -> Self {
        self.branch = Some(branch.into());
        self
    }

    /// Authenticate with an `http.extraHeader` value.
    #[must_use]
    pub fn with_extra_header(mut self, header: impl Into<String>) -> Self {
        self.extra_header = Some(header.into());
        self
    }
}

impl fmt::Debug for CloneOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CloneOptions")
            .field("branch", &self.branch)
            .field(
                "extra_header",
                &self.extra_header.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// A repository directory prepared for one tier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedRepo {
    tier: CacheTier,
    path: PathBuf,
    shallow: bool,
    reused: bool,
}

impl CachedRepo {
    /// The tier this directory belongs to.
    pub fn tier(&self) -> CacheTier {
        self.tier
    }

    /// The repository directory.
    pub fn path(&self) -> &Path {
        self.path.as_path()
    }

    /// The shallow marker measured by `git rev-parse --is-shallow-repository`.
    ///
    /// `true` for every [`CacheTier::Head`] entry and `false` for every
    /// [`CacheTier::History`] entry; [`GitCache::ensure`] refuses to return a
    /// cache that disagrees with its tier.
    pub fn is_shallow(&self) -> bool {
        self.shallow
    }

    /// Whether an existing cache directory was reused instead of cloned.
    pub fn was_reused(&self) -> bool {
        self.reused
    }
}

/// A cache root plus the [`Git`] handle used to populate it.
#[derive(Debug, Clone)]
pub struct GitCache {
    root: PathBuf,
    git: Git,
}

impl GitCache {
    /// A cache rooted at `root` using the `git` on `PATH`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_git(root, Git::new())
    }

    /// A cache rooted at `root` using a custom [`Git`] handle (program,
    /// timeout).
    pub fn with_git(root: impl Into<PathBuf>, git: Git) -> Self {
        Self {
            root: root.into(),
            git,
        }
    }

    /// The cache root.
    pub fn root(&self) -> &Path {
        self.root.as_path()
    }

    /// The [`Git`] handle used by this cache.
    pub fn git(&self) -> &Git {
        &self.git
    }

    /// Where the default-options entry of `tier` and `url` lives.
    pub fn path_for(&self, tier: CacheTier, url: &str) -> PathBuf {
        self.path_for_options(tier, url, &CloneOptions::default())
    }

    /// Where the entry of `tier`, `url` and `options` lives.
    ///
    /// The key contains the tier, a sanitised URL slug and a hash of the tier,
    /// URL and branch, so two tiers or two URLs can never collide.
    pub fn path_for_options(&self, tier: CacheTier, url: &str, options: &CloneOptions) -> PathBuf {
        self.root
            .join(tier.as_str())
            .join(cache_key(tier, url, options))
    }

    /// Remove the cache entry for `tier`, `url` and `options`.
    ///
    /// Missing entries are a success, so cleanup is idempotent. Transient
    /// removal failures (including Windows sharing and lock violations) are
    /// retried briefly before an error is returned.
    pub fn purge_entry(&self, tier: CacheTier, url: &str, options: &CloneOptions) -> Result<()> {
        if url.trim().is_empty() {
            return Err(GitError::EmptyUrl);
        }
        remove_path(&self.path_for_options(tier, url, options))
    }

    /// Remove the entire cache root, including every tier and repository entry.
    ///
    /// Missing roots are a success. Only paths below this cache root are
    /// touched; run artifacts and state databases must live elsewhere.
    pub fn purge_root(&self) -> Result<()> {
        remove_path(&self.root)
    }

    /// Clone `url` into the `tier` cache entry, or reuse it when it already
    /// exists and matches the tier.
    ///
    /// A directory whose layout or shallow marker disagrees with `tier` is
    /// removed and cloned again; a failed clone never leaves a half-populated
    /// cache behind.
    pub fn ensure(&self, tier: CacheTier, url: &str, options: &CloneOptions) -> Result<CachedRepo> {
        if url.trim().is_empty() {
            return Err(GitError::EmptyUrl);
        }
        let path = self.path_for_options(tier, url, options);
        if path.exists() {
            match self.reusable(tier, &path)? {
                Some(shallow) => {
                    tracing::debug!(
                        tier = tier.as_str(),
                        path = %path.display(),
                        "reusing git cache"
                    );
                    return Ok(CachedRepo {
                        tier,
                        path,
                        shallow,
                        reused: true,
                    });
                }
                None => {
                    tracing::warn!(
                        tier = tier.as_str(),
                        path = %path.display(),
                        "git cache does not match its tier; rebuilding it"
                    );
                    remove_path(&path)?;
                }
            }
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| GitError::Io {
                context: format!("create cache directory {}", parent.display()),
                source,
            })?;
        }
        tracing::debug!(
            tier = tier.as_str(),
            url = %redact_url(url),
            path = %path.display(),
            "cloning into git cache"
        );
        let cloned = match tier {
            CacheTier::Head => self.clone_head(url, &path, options),
            CacheTier::History => self.clone_history(url, &path, options),
        };
        if let Err(error) = cloned {
            let _ = remove_path(&path);
            return Err(error);
        }
        let shallow = self.git.is_shallow(&path)?;
        check_tier(tier, &path, shallow)?;
        Ok(CachedRepo {
            tier,
            path,
            shallow,
            reused: false,
        })
    }

    /// [`GitCache::ensure`] for a discovered repository, using its resolved
    /// clone URL.
    pub fn ensure_repo(
        &self,
        tier: CacheTier,
        repo: &RepoInfo,
        options: &CloneOptions,
    ) -> Result<CachedRepo> {
        let cached = self.ensure(tier, &repo.resolved_clone_url(), options)?;
        tracing::debug!(
            repo = %repo.full_name,
            tier = tier.as_str(),
            reused = cached.was_reused(),
            "git cache ready"
        );
        Ok(cached)
    }

    /// Fetch new commits into an existing cache entry.
    ///
    /// For the head tier the fetched tip is moved onto the local branch with
    /// `git update-ref`, so `ls-tree HEAD` sees the newest commit without ever
    /// checking out a working tree. For the history tier a prune/force fetch
    /// updates every mirrored ref.
    pub fn refresh(&self, repo: &CachedRepo, options: &CloneOptions) -> Result<()> {
        match repo.tier {
            CacheTier::Head => {
                let branch = match options.branch.as_deref() {
                    Some(branch) => branch.to_owned(),
                    None => self.current_branch(repo.path())?,
                };
                let mut fetch = self.git.command(Some(repo.path()));
                fetch
                    .args(["fetch", "--depth", "1", "--no-tags", "origin"])
                    .arg(&branch);
                apply_extra_header(&mut fetch, options.extra_header.as_deref());
                self.git.execute(
                    fetch,
                    format!("git fetch --depth 1 in {}", repo.path().display()),
                )?;
                let mut update = self.git.command(Some(repo.path()));
                update.args(["update-ref", &format!("refs/heads/{branch}"), "FETCH_HEAD"]);
                self.git.execute(
                    update,
                    format!(
                        "git update-ref refs/heads/{branch} in {}",
                        repo.path().display()
                    ),
                )?;
            }
            CacheTier::History => {
                let mut fetch = self.git.command(Some(repo.path()));
                fetch.args(["fetch", "--prune", "--force", "--tags", "origin"]);
                apply_extra_header(&mut fetch, options.extra_header.as_deref());
                self.git.execute(
                    fetch,
                    format!("git fetch --prune in {}", repo.path().display()),
                )?;
            }
        }
        Ok(())
    }

    fn reusable(&self, tier: CacheTier, path: &Path) -> Result<Option<bool>> {
        let layout_ok = match tier {
            CacheTier::Head => path.join(".git").is_dir(),
            CacheTier::History => path.join("HEAD").is_file() && path.join("objects").is_dir(),
        };
        if !layout_ok {
            return Ok(None);
        }
        let shallow = match self.git.is_shallow(path) {
            Ok(shallow) => shallow,
            // A repository-level failure means an interrupted clone left
            // garbage behind: rebuild it. Infrastructure failures (git missing,
            // IO errors) are surfaced instead of deleting healthy caches.
            Err(GitError::Command { .. } | GitError::Parse { .. }) => return Ok(None),
            Err(error) => return Err(error),
        };
        let matches_tier = match tier {
            CacheTier::Head => shallow,
            CacheTier::History => !shallow,
        };
        Ok(matches_tier.then_some(shallow))
    }

    fn clone_head(&self, url: &str, target: &Path, options: &CloneOptions) -> Result<()> {
        let mut command = self.git.command(None);
        command.args([
            "-c",
            "http.lowSpeedLimit=1000",
            "-c",
            "http.lowSpeedTime=30",
            "-c",
            "http.version=HTTP/1.1",
        ]);
        command.arg("clone").args([
            "--depth",
            "1",
            "--single-branch",
            "--no-checkout",
            "--no-tags",
        ]);
        if let Some(branch) = options.branch.as_deref() {
            command.arg("--branch").arg(branch);
        }
        command.arg(url).arg(target);
        apply_extra_header(&mut command, options.extra_header.as_deref());
        self.git
            .execute(command, format!("git clone --depth 1 {}", redact_url(url)))?;
        Ok(())
    }

    fn clone_history(&self, url: &str, target: &Path, options: &CloneOptions) -> Result<()> {
        let mut command = self.git.command(None);
        command.args([
            "-c",
            "http.lowSpeedLimit=1000",
            "-c",
            "http.lowSpeedTime=30",
            "-c",
            "http.version=HTTP/1.1",
        ]);
        command.arg("clone").arg("--mirror").arg(url).arg(target);
        apply_extra_header(&mut command, options.extra_header.as_deref());
        self.git
            .execute(command, format!("git clone --mirror {}", redact_url(url)))?;
        Ok(())
    }

    fn current_branch(&self, path: &Path) -> Result<String> {
        let mut command = self.git.command(Some(path));
        command.args(["symbolic-ref", "--quiet", "--short", "HEAD"]);
        match self.git.execute(
            command,
            format!("git symbolic-ref HEAD in {}", path.display()),
        ) {
            Ok(output) => {
                let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if branch.is_empty() {
                    Err(GitError::InvalidCache {
                        tier: CacheTier::Head,
                        path: path.to_path_buf(),
                        reason: "the head cache has a detached HEAD; pass CloneOptions::branch"
                            .to_owned(),
                    })
                } else {
                    Ok(branch)
                }
            }
            Err(error) => Err(GitError::InvalidCache {
                tier: CacheTier::Head,
                path: path.to_path_buf(),
                reason: format!(
                    "cannot resolve the cached branch ({error}); pass CloneOptions::branch"
                ),
            }),
        }
    }
}

/// Whether an existing cache directory really has the tier layout.
fn check_tier(tier: CacheTier, path: &Path, shallow: bool) -> Result<()> {
    let matches_tier = match tier {
        CacheTier::Head => shallow,
        CacheTier::History => !shallow,
    };
    if matches_tier {
        return Ok(());
    }
    let reason = match tier {
        CacheTier::Head => "a head cache must be a shallow clone",
        CacheTier::History => "a history cache must be a complete, non-shallow mirror",
    };
    Err(GitError::TierViolation {
        tier,
        path: path.to_path_buf(),
        reason: reason.to_owned(),
    })
}

/// `http.extraHeader` via environment configuration: never in an argv, never in
/// a log line.
fn apply_extra_header(command: &mut std::process::Command, header: Option<&str>) {
    let Some(header) = header else {
        return;
    };
    command
        .env("GIT_CONFIG_COUNT", "3")
        .env("GIT_CONFIG_KEY_2", "http.extraHeader")
        .env("GIT_CONFIG_VALUE_2", header);
}

fn remove_path(path: &Path) -> Result<()> {
    for attempt in 0..REMOVE_ATTEMPTS {
        match remove_once(path) {
            Ok(()) => return Ok(()),
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(source) if attempt + 1 < REMOVE_ATTEMPTS && is_transient_remove_error(&source) => {
                thread::sleep(REMOVE_RETRY_DELAY);
            }
            Err(source) => {
                return Err(GitError::Io {
                    context: format!("remove {}", path.display()),
                    source,
                });
            }
        }
    }
    unreachable!("the removal loop returns on its final attempt")
}

fn remove_once(path: &Path) -> std::io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

fn is_transient_remove_error(error: &std::io::Error) -> bool {
    if matches!(
        error.kind(),
        std::io::ErrorKind::Interrupted | std::io::ErrorKind::PermissionDenied
    ) {
        return true;
    }
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(5 | 32 | 33 | 145)) {
        return true;
    }
    #[cfg(unix)]
    if matches!(error.raw_os_error(), Some(16 | 26 | 39)) {
        return true;
    }
    false
}

fn cache_key(tier: CacheTier, url: &str, options: &CloneOptions) -> String {
    // Credentials must never be persisted in a directory name; only the
    // sanitised URL takes part in the key.
    let sanitized = redact_url(url);
    let mut hash = Fnv1a::new();
    hash.update(tier.as_str().as_bytes());
    hash.update(b"\0");
    hash.update(sanitized.as_bytes());
    hash.update(b"\0");
    hash.update(options.branch.as_deref().unwrap_or_default().as_bytes());
    format!(
        "{}-{}-{:016x}",
        tier.as_str(),
        slug_for(&sanitized),
        hash.finish()
    )
}

/// Remove credentials from an HTTP(S) URL's userinfo section before the URL is
/// logged or hashed.
fn redact_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_owned();
    };
    let authority_start = scheme_end + 3;
    let rest = &url[authority_start..];
    let authority_len = rest.find('/').unwrap_or(rest.len());
    let authority = &rest[..authority_len];
    let Some(at) = authority.rfind('@') else {
        return url.to_owned();
    };
    format!("{}://***{}", &url[..scheme_end], &rest[at..])
}

/// A short, filesystem-safe prefix for humans looking at the cache directory.
fn slug_for(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let segments: Vec<&str> = trimmed.split('/').filter(|part| !part.is_empty()).collect();
    let start = segments.len().saturating_sub(2);
    let slug = sanitize(&segments[start..].join("-"));
    if slug.is_empty() {
        "repo".to_owned()
    } else {
        slug.chars().take(32).collect()
    }
}

fn sanitize(value: &str) -> String {
    let mut sanitized = String::with_capacity(value.len());
    let mut pending_separator = false;
    for character in value.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '_') {
            if pending_separator && !sanitized.is_empty() {
                sanitized.push('-');
            }
            pending_separator = false;
            sanitized.push(character.to_ascii_lowercase());
        } else {
            pending_separator = true;
        }
    }
    sanitized
}

/// Deterministic 64-bit FNV-1a; used instead of `DefaultHasher` so a cache
/// directory keeps its name across processes and Rust releases.
struct Fnv1a(u64);

impl Fnv1a {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    fn new() -> Self {
        Self(Self::OFFSET_BASIS)
    }

    fn update(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u64::from(*byte);
            self.0 = self.0.wrapping_mul(Self::PRIME);
        }
    }

    fn finish(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_keys_separate_tiers_and_urls() {
        let options = CloneOptions::default();
        let a = cache_key(CacheTier::Head, "https://gitee.com/a/b.git", &options);
        let b = cache_key(CacheTier::History, "https://gitee.com/a/b.git", &options);
        let c = cache_key(CacheTier::Head, "https://gitee.com/c/d.git", &options);
        assert_ne!(a, b, "tiers must not share a cache key");
        assert_ne!(a, c, "URLs must not share a cache key");
        assert_eq!(
            a,
            cache_key(CacheTier::Head, "https://gitee.com/a/b.git", &options)
        );
        assert!(a.starts_with("head-"));
        assert!(b.starts_with("history-"));
    }

    #[test]
    fn cache_keys_separate_branches() {
        let main = cache_key(
            CacheTier::Head,
            "https://gitee.com/a/b.git",
            &CloneOptions::new().with_branch("main"),
        );
        let dev = cache_key(
            CacheTier::Head,
            "https://gitee.com/a/b.git",
            &CloneOptions::new().with_branch("dev"),
        );
        assert_ne!(main, dev);
    }

    #[test]
    fn credentials_never_reach_a_cache_key() {
        let options = CloneOptions::default();
        // Built at run time so no credential-shaped literal lives in the tree.
        let with_credential = |marker: &str| format!("https://user:{marker}@gitee.com/a/b.git");
        let first = cache_key(CacheTier::Head, &with_credential("1"), &options);
        let second = cache_key(CacheTier::Head, &with_credential("2"), &options);
        assert_eq!(
            first, second,
            "rotating the credential must not fork the cache"
        );
    }

    #[test]
    fn redacts_http_userinfo_only() {
        assert_eq!(
            redact_url("https://user:pw@gitee.com/a/b.git"),
            "https://***@gitee.com/a/b.git"
        );
        assert_eq!(
            redact_url("https://gitee.com/a/b.git"),
            "https://gitee.com/a/b.git"
        );
        assert_eq!(
            redact_url("git@github.com:a/b.git"),
            "git@github.com:a/b.git"
        );
    }

    #[test]
    fn slugs_are_filesystem_safe_and_short() {
        assert_eq!(slug_for("https://gitee.com/owner/repo.git"), "owner-repo");
        assert_eq!(slug_for("file:///C:/tmp/中文/repo"), "repo");
        assert_eq!(
            slug_for("https://gitee.com/a/very-long-repository-name-that-keeps-going.git").len(),
            32
        );
    }

    #[test]
    fn debug_masks_the_extra_header() {
        let options = CloneOptions::new().with_extra_header("Authorization: Bearer secret");
        let rendered = format!("{options:?}");
        assert!(!rendered.contains("secret"));
        assert!(rendered.contains("redacted"));
    }

    #[test]
    fn extra_header_extends_the_guaranteed_git_config() {
        let git = Git::new();
        let mut command = git.command(None);
        apply_extra_header(&mut command, Some("PRIVATE-TOKEN: synthetic"));
        let envs: std::collections::HashMap<_, _> = command
            .get_envs()
            .map(|(key, value)| {
                (
                    key.to_string_lossy().into_owned(),
                    value.map(|value| value.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert_eq!(
            envs.get("GIT_CONFIG_COUNT")
                .and_then(|value| value.as_deref()),
            Some("3")
        );
        assert_eq!(
            envs.get("GIT_CONFIG_KEY_0")
                .and_then(|value| value.as_deref()),
            Some("core.longpaths")
        );
        assert_eq!(
            envs.get("GIT_CONFIG_KEY_1")
                .and_then(|value| value.as_deref()),
            Some("credential.helper")
        );
        assert_eq!(
            envs.get("GIT_CONFIG_KEY_2")
                .and_then(|value| value.as_deref()),
            Some("http.extraHeader")
        );
    }
}
