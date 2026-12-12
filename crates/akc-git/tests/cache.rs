//! Tiered cache behaviour: shallow HEAD clones, full history mirrors, reuse,
//! refresh and strict separation of the two tiers.

mod common;

use std::fs;

use akc_core::models::RepoInfo;
use akc_git::{CacheTier, CloneOptions, GitCache, GitError, is_shallow, list_tree, rev_list};
use common::TempRepo;

fn source_with_two_commits() -> TempRepo {
    let source = TempRepo::new();
    source.write("a.txt", "one");
    source.commit("one");
    source.write("b.txt", "two");
    source.commit("two");
    source
}

fn cached_paths(repo: &akc_git::CachedRepo) -> Vec<String> {
    list_tree(repo.path(), "HEAD")
        .expect("list cached tree")
        .into_iter()
        .map(|entry| entry.path)
        .collect()
}

#[test]
fn head_cache_is_a_shallow_clone_and_is_reused() {
    let source = source_with_two_commits();
    assert_eq!(
        rev_list(source.path(), &["HEAD"])
            .expect("source rev-list")
            .len(),
        2
    );
    let cache_root = tempfile::tempdir().expect("temp dir");
    let cache = GitCache::new(cache_root.path().join("cache"));
    let url = source.file_url();

    let head = cache
        .ensure(CacheTier::Head, &url, &CloneOptions::default())
        .expect("ensure head");
    assert_eq!(head.tier(), CacheTier::Head);
    assert!(head.is_shallow(), "the head tier must clone shallow");
    assert!(!head.was_reused());
    assert!(
        head.path().join(".git").is_dir(),
        "head tier is a worktree clone"
    );
    // `--depth 1` over a two-commit history leaves exactly one commit.
    assert_eq!(
        rev_list(head.path(), &["HEAD"])
            .expect("cached rev-list")
            .len(),
        1
    );
    // The shallow clone still carries every blob of the tip tree with sizes.
    let entries = list_tree(head.path(), "HEAD").expect("list the shallow tree");
    assert_eq!(entries.len(), 2);
    let a = entries
        .iter()
        .find(|entry| entry.path == "a.txt")
        .expect("a.txt in the shallow clone");
    assert_eq!(a.size, Some(3));
    assert_eq!(cache.path_for(CacheTier::Head, &url), head.path());

    let again = cache
        .ensure(CacheTier::Head, &url, &CloneOptions::default())
        .expect("ensure head again");
    assert_eq!(again.path(), head.path());
    assert!(again.was_reused(), "a second ensure must reuse the clone");
    assert!(again.is_shallow());
}

#[test]
fn history_cache_is_a_complete_bare_mirror() {
    let source = source_with_two_commits();
    let cache_root = tempfile::tempdir().expect("temp dir");
    let cache = GitCache::new(cache_root.path().join("cache"));
    let url = source.file_url();

    let history = cache
        .ensure(CacheTier::History, &url, &CloneOptions::default())
        .expect("ensure history");
    assert_eq!(history.tier(), CacheTier::History);
    assert!(
        !history.is_shallow(),
        "the history tier must not be shallow"
    );
    assert!(!history.was_reused());
    // A `--mirror` clone is bare: it has HEAD/objects at the root and no .git.
    assert!(history.path().join("HEAD").is_file());
    assert!(history.path().join("objects").is_dir());
    assert!(!history.path().join(".git").exists());
    assert_eq!(
        rev_list(history.path(), &["HEAD"])
            .expect("mirror rev-list")
            .len(),
        2,
        "every commit must be present"
    );
}

#[test]
fn cache_tiers_and_urls_never_share_an_entry() {
    let first = TempRepo::new();
    first.write("a.txt", "one");
    first.commit("one");
    let second = TempRepo::new();
    second.write("b.txt", "two");
    second.commit("two");

    let cache_root = tempfile::tempdir().expect("temp dir");
    let cache = GitCache::new(cache_root.path().join("cache"));
    let first_url = first.file_url();
    let second_url = second.file_url();

    let head_path = cache.path_for(CacheTier::Head, &first_url);
    let history_path = cache.path_for(CacheTier::History, &first_url);
    let other_path = cache.path_for(CacheTier::Head, &second_url);
    assert_ne!(head_path, history_path, "tiers must not share a key");
    assert_ne!(head_path, other_path, "URLs must not share a key");
    assert!(head_path.starts_with(cache_root.path().join("cache").join("head")));
    assert!(history_path.starts_with(cache_root.path().join("cache").join("history")));

    let head = cache
        .ensure(CacheTier::Head, &first_url, &CloneOptions::default())
        .expect("ensure head");
    let history = cache
        .ensure(CacheTier::History, &first_url, &CloneOptions::default())
        .expect("ensure history");
    assert_eq!(head.path(), head_path);
    assert_eq!(history.path(), history_path);
    assert!(head.is_shallow());
    assert!(!history.is_shallow());
    assert!(is_shallow(head.path()).expect("recheck head"));
    assert!(!is_shallow(history.path()).expect("recheck history"));
}

#[test]
fn a_non_shallow_directory_in_the_head_tier_is_rebuilt() {
    let source = source_with_two_commits();
    let cache_root = tempfile::tempdir().expect("temp dir");
    let cache = GitCache::new(cache_root.path().join("cache"));
    let url = source.file_url();
    let path = cache.path_for(CacheTier::Head, &url);

    fs::create_dir_all(path.parent().expect("cache parent")).expect("create cache parent");
    // Plant a complete clone where a shallow one belongs.
    common::clone_repository(&url, &path);
    assert!(!is_shallow(&path).expect("planted clone"));

    let head = cache
        .ensure(CacheTier::Head, &url, &CloneOptions::default())
        .expect("rebuild head cache");
    assert!(
        head.is_shallow(),
        "the wrong-tier directory must be replaced"
    );
    assert!(!head.was_reused());
    assert_eq!(head.path(), path);
    assert_eq!(
        rev_list(head.path(), &["HEAD"])
            .expect("rebuilt rev-list")
            .len(),
        1
    );
}

#[test]
fn refresh_updates_both_tiers() {
    let source = TempRepo::new();
    source.write("a.txt", "one");
    let first = source.commit("one");
    let cache_root = tempfile::tempdir().expect("temp dir");
    let cache = GitCache::new(cache_root.path().join("cache"));
    let url = source.file_url();

    let head = cache
        .ensure(CacheTier::Head, &url, &CloneOptions::default())
        .expect("ensure head");
    let history = cache
        .ensure(CacheTier::History, &url, &CloneOptions::default())
        .expect("ensure history");
    assert_eq!(
        rev_list(head.path(), &["HEAD"]).expect("head rev-list"),
        vec![first.clone()]
    );

    source.write("b.txt", "two");
    let second = source.commit("two");

    cache
        .refresh(&head, &CloneOptions::default())
        .expect("refresh head");
    assert_eq!(
        rev_list(head.path(), &["HEAD"]).expect("refreshed head"),
        vec![second.clone()],
        "the cached head must move to the new tip"
    );
    assert!(is_shallow(head.path()).expect("still shallow"));

    cache
        .refresh(&history, &CloneOptions::default())
        .expect("refresh history");
    let mirror = rev_list(history.path(), &["HEAD"]).expect("refreshed history");
    assert_eq!(mirror, vec![second, first]);
}

#[test]
fn extra_headers_do_not_change_the_cache_key() {
    let source = TempRepo::new();
    source.write("a.txt", "one");
    source.commit("one");
    let cache_root = tempfile::tempdir().expect("temp dir");
    let cache = GitCache::new(cache_root.path().join("cache"));
    let url = source.file_url();
    let options = CloneOptions::new().with_extra_header("Authorization: Basic dGVzdA==");

    // The header is passed through the environment; a local transport ignores
    // it, so the clone must still succeed.
    let head = cache
        .ensure(CacheTier::Head, &url, &options)
        .expect("ensure with header");
    assert!(head.path().exists());
    assert_eq!(
        cache.path_for_options(CacheTier::Head, &url, &options),
        cache.path_for(CacheTier::Head, &url),
        "credentials must not fork the cache key"
    );
}

#[test]
fn ensure_repo_uses_the_discovered_clone_url() {
    let source = TempRepo::new();
    source.write("a.txt", "one");
    source.commit("one");
    let cache_root = tempfile::tempdir().expect("temp dir");
    let cache = GitCache::new(cache_root.path().join("cache"));
    let repo = RepoInfo {
        full_name: "owner/repo".to_owned(),
        clone_url: source.file_url(),
        ..RepoInfo::default()
    };

    let head = cache
        .ensure_repo(CacheTier::Head, &repo, &CloneOptions::default())
        .expect("ensure repo");
    assert!(head.is_shallow());
    assert!(head.path().exists());
}

#[test]
fn head_cache_honours_the_requested_branch() {
    let source = TempRepo::new();
    source.write("main-only.txt", "main");
    source.commit("main");
    common::run_git(source.path(), &["checkout", "-q", "-b", "dev"]);
    source.write("dev-only.txt", "dev");
    source.commit("dev");
    common::run_git(source.path(), &["checkout", "-q", "main"]);

    let cache_root = tempfile::tempdir().expect("temp dir");
    let cache = GitCache::new(cache_root.path().join("cache"));
    let url = source.file_url();

    let default_head = cache
        .ensure(CacheTier::Head, &url, &CloneOptions::default())
        .expect("ensure default branch");
    assert_eq!(cached_paths(&default_head), vec!["main-only.txt"]);

    let dev = cache
        .ensure(
            CacheTier::Head,
            &url,
            &CloneOptions::new().with_branch("dev"),
        )
        .expect("ensure dev branch");
    assert_ne!(
        dev.path(),
        default_head.path(),
        "a branch override needs its own cache entry"
    );
    let dev_paths = cached_paths(&dev);
    assert_eq!(dev_paths.len(), 2);
    assert!(dev_paths.contains(&"dev-only.txt".to_owned()));
    assert!(dev_paths.contains(&"main-only.txt".to_owned()));
}

#[test]
fn a_corrupt_cache_directory_is_rebuilt() {
    let source = source_with_two_commits();
    let cache_root = tempfile::tempdir().expect("temp dir");
    let cache = GitCache::new(cache_root.path().join("cache"));
    let url = source.file_url();
    let path = cache.path_for(CacheTier::Head, &url);

    // What an interrupted clone can leave behind: a `.git` directory that is
    // not a repository at all.
    fs::create_dir_all(path.join(".git")).expect("create fake .git");
    let head = cache
        .ensure(CacheTier::Head, &url, &CloneOptions::default())
        .expect("rebuild corrupt cache");
    assert!(head.is_shallow());
    assert!(!head.was_reused());
    assert_eq!(head.path(), path);
    assert_eq!(cached_paths(&head), vec!["a.txt", "b.txt"]);
}

#[test]
fn empty_urls_are_rejected() {
    let cache_root = tempfile::tempdir().expect("temp dir");
    let cache = GitCache::new(cache_root.path());
    match cache.ensure(CacheTier::Head, "   ", &CloneOptions::default()) {
        Err(GitError::EmptyUrl) => {}
        other => panic!("expected EmptyUrl, got {other:?}"),
    }
}

#[test]
fn purge_entry_removes_only_the_selected_url_and_tier() {
    let cache_root = tempfile::tempdir().expect("temp dir");
    let cache = GitCache::new(cache_root.path().join("cache"));
    let first_url = "https://example.invalid/owner/first.git";
    let second_url = "https://example.invalid/owner/second.git";
    let options = CloneOptions::new().with_branch("main");
    let head = cache.path_for_options(CacheTier::Head, first_url, &options);
    let history = cache.path_for_options(CacheTier::History, first_url, &options);
    let other = cache.path_for_options(CacheTier::Head, second_url, &options);
    for path in [&head, &history, &other] {
        fs::create_dir_all(path).expect("create fake cache entry");
        fs::write(path.join("marker"), "keep").expect("write marker");
    }

    cache
        .purge_entry(CacheTier::Head, first_url, &options)
        .expect("purge head entry");

    assert!(!head.exists(), "the selected head entry must be removed");
    assert!(history.exists(), "the history tier must be independent");
    assert!(other.exists(), "another URL must not be touched");
}

#[test]
fn purge_root_removes_all_cache_entries_but_not_siblings() {
    let temp = tempfile::tempdir().expect("temp dir");
    let root = temp.path().join("cache");
    let cache = GitCache::new(&root);
    let head = cache.path_for(CacheTier::Head, "https://example.invalid/a/b.git");
    let history = cache.path_for(CacheTier::History, "https://example.invalid/a/b.git");
    fs::create_dir_all(&head).expect("create head entry");
    fs::create_dir_all(&history).expect("create history entry");
    let artifact = temp.path().join("reports").join("summary.json");
    fs::create_dir_all(artifact.parent().expect("artifact parent")).expect("create reports");
    fs::write(&artifact, "{}").expect("write artifact");

    cache.purge_root().expect("purge cache root");

    assert!(!root.exists(), "the whole cache root must be removed");
    assert!(
        artifact.is_file(),
        "artifacts outside the cache must survive"
    );
    cache
        .purge_root()
        .expect("purging a missing root is idempotent");
}
