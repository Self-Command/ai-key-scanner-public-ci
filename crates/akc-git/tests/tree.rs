//! `ls-tree` / `rev-list` / shallow-marker behaviour, exercised against real
//! repositories created inside the test.

mod common;

use akc_git::{EntryKind, GitError, is_shallow, list_tree, rev_list};
use common::TempRepo;

#[test]
fn list_tree_reports_paths_sizes_modes_and_object_ids() {
    let repo = TempRepo::new();
    let env_body = "KEY=value\n";
    let chinese_body = "你好，世界\n";
    repo.write(".env", env_body);
    repo.write("src/main.rs", "fn main() {}\n");
    repo.write("docs/中文 说明.md", chinese_body);
    repo.write("logo.png", [0u8, 1, 2, 3, 0, 255]);
    repo.commit("fixture");

    let entries = list_tree(repo.path(), "HEAD").expect("list tree");

    let mut paths: Vec<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        vec![".env", "docs/中文 说明.md", "logo.png", "src/main.rs"]
    );

    let env = entries
        .iter()
        .find(|entry| entry.path == ".env")
        .expect(".env entry");
    assert_eq!(env.kind, EntryKind::Blob);
    assert!(env.is_blob());
    assert!(!env.is_submodule());
    assert!(!env.is_symlink());
    assert_eq!(env.mode, 0o100644);
    assert_eq!(env.size, Some(env_body.len() as u64));
    assert_eq!(env.oid.len(), 40);

    let sha = String::from_utf8(repo.git(&["rev-parse", "HEAD:.env"])).expect("utf-8 sha");
    assert_eq!(env.oid, sha.trim());

    // `-z` keeps the non-ASCII path intact and `-l` reports the real size.
    let chinese = entries
        .iter()
        .find(|entry| entry.path == "docs/中文 说明.md")
        .expect("non-ASCII path survived ls-tree");
    assert_eq!(chinese.size, Some(chinese_body.len() as u64));

    let binary = entries
        .iter()
        .find(|entry| entry.path == "logo.png")
        .expect("binary entry");
    assert_eq!(binary.size, Some(6));
}

#[test]
fn list_tree_lists_a_bare_mirror_without_a_working_tree() {
    let source = TempRepo::new();
    source.write("a.txt", "one");
    source.commit("one");

    let mirror_root = tempfile::tempdir().expect("temp dir");
    let mirror = mirror_root.path().join("mirror.git");
    common::run_git(
        mirror_root.path(),
        &[
            "clone",
            "--quiet",
            "--mirror",
            &source.file_url(),
            "mirror.git",
        ],
    );

    let entries = list_tree(&mirror, "HEAD").expect("list bare mirror");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, "a.txt");
    assert_eq!(entries[0].size, Some(3));
    assert!(!mirror.join(".git").exists());
}

#[test]
fn rev_list_returns_sha_lines_in_history_order() {
    let repo = TempRepo::new();
    repo.write("a.txt", "one");
    let first = repo.commit("one");
    repo.write("b.txt", "two");
    let second = repo.commit("two");
    repo.write("c.txt", "three");
    let third = repo.commit("three");

    assert_eq!(
        rev_list(repo.path(), &["HEAD"]).expect("rev-list HEAD"),
        vec![third.clone(), second.clone(), first.clone()]
    );
    assert_eq!(
        rev_list(repo.path(), &["--max-count=1", "HEAD"]).expect("rev-list --max-count"),
        vec![third.clone()]
    );
    let range = rev_list(repo.path(), &[&format!("{first}..HEAD")]).expect("rev-list range");
    assert_eq!(range, vec![third, second]);
}

#[test]
fn a_normal_repository_is_not_shallow() {
    let repo = TempRepo::new();
    repo.write("a.txt", "one");
    repo.commit("one");
    assert!(!is_shallow(repo.path()).expect("is_shallow"));
}

#[test]
fn directories_that_are_not_repositories_produce_command_errors() {
    let dir = tempfile::tempdir().expect("temp dir");

    match list_tree(dir.path(), "HEAD") {
        Err(GitError::Command { stderr, status, .. }) => {
            assert!(status.is_some());
            assert!(!stderr.is_empty(), "stderr must explain the failure");
        }
        other => panic!("expected a git command error, got {other:?}"),
    }

    match is_shallow(dir.path()) {
        Err(GitError::Command { .. }) => {}
        other => panic!("expected a git command error, got {other:?}"),
    }

    match rev_list(dir.path(), &["HEAD"]) {
        Err(GitError::Command { .. }) => {}
        other => panic!("expected a git command error, got {other:?}"),
    }
}
