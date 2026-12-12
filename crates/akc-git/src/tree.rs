//! Repository inspection that never touches the working tree: `ls-tree`,
//! `rev-list` and the shallow marker that separates the cache tiers.

use std::path::Path;

use crate::{Git, GitError, Result};

/// The object type of one `git ls-tree` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    /// A regular or symbolic-link blob.
    Blob,
    /// A directory (only present when `ls-tree` is asked for trees).
    Tree,
    /// A submodule commit.
    Commit,
}

impl EntryKind {
    /// The git object-type name.
    pub const fn as_str(self) -> &'static str {
        match self {
            EntryKind::Blob => "blob",
            EntryKind::Tree => "tree",
            EntryKind::Commit => "commit",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "blob" => Some(EntryKind::Blob),
            "tree" => Some(EntryKind::Tree),
            "commit" => Some(EntryKind::Commit),
            _ => None,
        }
    }
}

impl std::fmt::Display for EntryKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One entry of `git ls-tree -r -z -l`.
///
/// `size` is `None` when git prints `-` instead of a byte count (submodules);
/// it is `Some` for every blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    /// Repository-relative path, decoded lossily from git's raw bytes.
    pub path: String,
    /// Object id (40 hex characters locally, 64 in SHA-256 repositories).
    pub oid: String,
    /// Octal mode as an integer, e.g. `0o100644`.
    pub mode: u32,
    /// Blob size in bytes.
    pub size: Option<u64>,
    /// Object type.
    pub kind: EntryKind,
}

impl TreeEntry {
    /// Whether this entry is content the scanner can read.
    pub fn is_blob(&self) -> bool {
        self.kind == EntryKind::Blob
    }

    /// Whether this entry is a symbolic link.
    pub fn is_symlink(&self) -> bool {
        (self.mode & 0o170000) == 0o120000
    }

    /// Whether this entry is a submodule.
    pub fn is_submodule(&self) -> bool {
        self.kind == EntryKind::Commit
    }
}

impl Git {
    /// List every entry reachable under `refspec` without checking it out.
    ///
    /// Uses `git ls-tree -r -z -l`, so paths are NUL-delimited and never
    /// quoted: spaces, tabs and non-ASCII names arrive intact. Submodules are
    /// reported with [`EntryKind::Commit`] and no size.
    pub fn list_tree(&self, repo_dir: &Path, refspec: &str) -> Result<Vec<TreeEntry>> {
        let mut command = self.command(Some(repo_dir));
        command.args(["-c", "core.quotePath=false"]);
        command.args(["ls-tree", "-r", "-z", "-l", refspec]);
        let context = format!("git ls-tree {refspec} in {}", repo_dir.display());
        let output = self.execute(command, context)?;
        parse_ls_tree(&output.stdout)
    }

    /// Run `git rev-list` and return its non-empty output lines.
    ///
    /// The arguments are passed through untouched; the helper is meant for SHA
    /// producing invocations such as `["--max-count", "10", "HEAD"]`. History
    /// bounds and commit counts are built on top of it.
    pub fn rev_list(&self, repo_dir: &Path, args: &[&str]) -> Result<Vec<String>> {
        let mut command = self.command(Some(repo_dir));
        command.arg("rev-list").args(args);
        let context = format!("git rev-list {} in {}", args.join(" "), repo_dir.display());
        let output = self.execute(command, context)?;
        let text = String::from_utf8_lossy(&output.stdout);
        Ok(text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect())
    }

    /// Whether `repo_dir` is a shallow clone.
    ///
    /// This is the tier assertion behind [`crate::GitCache::ensure`]: a `head`
    /// cache must be shallow, a `history` cache must not be.
    pub fn is_shallow(&self, repo_dir: &Path) -> Result<bool> {
        let mut command = self.command(Some(repo_dir));
        command.args(["rev-parse", "--is-shallow-repository"]);
        let context = format!(
            "git rev-parse --is-shallow-repository in {}",
            repo_dir.display()
        );
        let output = self.execute(command, context)?;
        let value = String::from_utf8_lossy(&output.stdout);
        match value.trim() {
            "true" => Ok(true),
            "false" => Ok(false),
            other => Err(GitError::Parse {
                context: format!("git rev-parse in {}", repo_dir.display()),
                detail: format!("expected true or false, got {other:?}"),
            }),
        }
    }
}

fn parse_ls_tree(payload: &[u8]) -> Result<Vec<TreeEntry>> {
    let mut entries = Vec::new();
    for record in payload.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            return Err(parse_error("ls-tree record has no tab separator"));
        };
        let meta = std::str::from_utf8(&record[..tab])
            .map_err(|_| parse_error("ls-tree metadata is not valid UTF-8"))?;
        let path = String::from_utf8_lossy(&record[tab + 1..]).into_owned();
        // `-l` pads the size column with spaces, so splitting on whitespace is
        // the only safe way to read the four metadata fields.
        let fields: Vec<&str> = meta.split_whitespace().collect();
        if fields.len() != 4 {
            return Err(parse_error(&format!(
                "ls-tree record has {} metadata fields, expected 4",
                fields.len()
            )));
        }
        let mode = u32::from_str_radix(fields[0], 8)
            .map_err(|_| parse_error(&format!("ls-tree mode {:?} is not octal", fields[0])))?;
        let kind = EntryKind::parse(fields[1]).ok_or_else(|| {
            parse_error(&format!("ls-tree object type {:?} is unknown", fields[1]))
        })?;
        let size = if fields[3] == "-" {
            None
        } else {
            Some(fields[3].parse::<u64>().map_err(|_| {
                parse_error(&format!("ls-tree size {:?} is not a number", fields[3]))
            })?)
        };
        entries.push(TreeEntry {
            path,
            oid: fields[2].to_owned(),
            mode,
            size,
            kind,
        });
    }
    Ok(entries)
}

fn parse_error(detail: &str) -> GitError {
    GitError::Parse {
        context: "git ls-tree".to_owned(),
        detail: detail.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_padded_sizes_and_non_ascii_paths() {
        let payload = b"100644 blob 1111111111111111111111111111111111111111       4\tdocs/\xe4\xb8\xad\xe6\x96\x87 \xe8\xaf\xb4\xe6\x98\x8e.md\0";
        let entries = parse_ls_tree(payload).expect("parse");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "docs/中文 说明.md");
        assert_eq!(entries[0].oid, "1".repeat(40));
        assert_eq!(entries[0].mode, 0o100644);
        assert_eq!(entries[0].size, Some(4));
        assert_eq!(entries[0].kind, EntryKind::Blob);
        assert!(entries[0].is_blob());
    }

    #[test]
    fn keeps_tabs_and_newlines_inside_paths() {
        let payload = b"100644 blob 1111111111111111111111111111111111111111 1\ta\tb\nc\0";
        let entries = parse_ls_tree(payload).expect("parse");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "a\tb\nc");
        assert_eq!(entries[0].size, Some(1));
    }

    #[test]
    fn parses_submodule_entries_without_a_size() {
        let payload = b"160000 commit 2222222222222222222222222222222222222222 -\tvendor/lib\0";
        let entries = parse_ls_tree(payload).expect("parse");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].kind, EntryKind::Commit);
        assert_eq!(entries[0].size, None);
        assert!(entries[0].is_submodule());
        assert!(!entries[0].is_blob());
    }

    #[test]
    fn recognises_symlink_modes() {
        let entry = TreeEntry {
            path: "link".to_owned(),
            oid: "3".repeat(40),
            mode: 0o120000,
            size: Some(7),
            kind: EntryKind::Blob,
        };
        assert!(entry.is_symlink());
        assert!(!entry.is_submodule());
    }

    #[test]
    fn rejects_records_without_a_tab() {
        match parse_ls_tree(b"100644 blob 1111 1") {
            Err(GitError::Parse { .. }) => {}
            other => panic!("expected a parse error, got {other:?}"),
        }
    }

    #[test]
    fn rejects_unknown_object_types() {
        match parse_ls_tree(b"100644 tag 1111 1\tpath\0") {
            Err(GitError::Parse { .. }) => {}
            other => panic!("expected a parse error, got {other:?}"),
        }
    }
}
