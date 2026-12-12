# Large repository samples

These samples feed the head-scan and full-history performance rows in
`baseline.md`. Build them on a fast local disk; the 100 MiB working tree and the
50k-commit chain are intentionally larger than the control repositories.

Run the commands in Git Bash, WSL, or Linux. They use only `git`, POSIX shell,
`sha256sum`, `head`, `tr`, and `seq`; no Python is required. On Windows use Git
Bash (Git for Windows includes it).

## Target shapes

| sample | files | bytes | commits | used for |
|---|---|---|---|---|
| `head-large` | 2000 | about 100 MiB | base + N | head P50/P95, path priority, skip/binary behavior, RSS |
| `history-5k` | 2000 | about 100 MiB | base + 5000 | full-history Kingfisher, 10-minute budget |
| `history-50k` | 2000 | about 100 MiB | base + 50000 | stress / RSS, optional nightly |

The commit counts in the table include the base commit. A `5k` chain is
5001 commits; a `50k` chain is 50001 commits.

## 1. Base tree: 2000 files, about 100 MiB

```sh
set -eu
REPO=/tmp/akc-large-repo
rm -rf "$REPO"
mkdir -p "$REPO"
cd "$REPO"

git init -q -b main
git config user.name 'AKC Fixtures'
git config user.email 'fixtures@akc.invalid'
git config core.autocrlf false
git config core.safecrlf false
git config core.filemode false

for d in $(seq 1 20); do
  d=$(printf '%02d' "$d")
  mkdir -p "src/group-$d"
  for f in $(seq 1 100); do
    f=$(printf '%03d' "$f")
    {
      printf 'group %s file %s\n' "$d" "$f"
      head -c 50000 /dev/zero | tr '\0' 'A'
      printf '\n'
    } > "src/group-$d/file-$f.txt"
  done
done

# Optional: one synthetic key for first-finding measurements. This key is
# derived exactly like fixtures/repos/scripts/generate.sh and is not a
# credential. Do not substitute a real key.
if [ "${AKC_ADD_SYNTHETIC_KEY:-0}" = "1" ]; then
  body=$(printf '%s' 'akc-fixture-v1|head-key-repo|settings' | sha256sum | cut -c1-24)
  printf '# AKC fixture - synthetic key, never a credential.\nOPENAI_API_KEY=%s%s\n' \
    'sk-proj-akcfixture-' "$body" > .env
fi

git add -A
GIT_AUTHOR_NAME='AKC Fixtures' GIT_AUTHOR_EMAIL='fixtures@akc.invalid' \
GIT_COMMITTER_NAME='AKC Fixtures' GIT_COMMITTER_EMAIL='fixtures@akc.invalid' \
GIT_AUTHOR_DATE='2026-01-06T00:00:00Z' GIT_COMMITTER_DATE='2026-01-06T00:00:00Z' \
  git commit -q -m 'perf: base tree (2000 files, about 100 MiB)'

BASE=$(git rev-parse HEAD)
printf 'base=%s\n' "$BASE"
git ls-files | wc -l          # 2000 (2001 with .env)
du -sh .
```

Notes:

- Each file is about 50 KB; 2000 files is about 100 MiB. The padding is ASCII
  `A`, so Git compresses the repository very well.
- The tree has no vendor/node_modules directory. For skip-path timing, add
  200 files under `node_modules/` before the base commit.
- `core.autocrlf=false` prevents Windows from rewriting the file contents on
  checkout.

## 2. Add 5k or 50k commits (fast-import)

This is the fast path for the full-history sample. It creates empty commits
whose trees all equal the base tree; no file I/O is performed per commit.

```sh
set -eu
REPO=/tmp/akc-large-repo
cd "$REPO"
BASE=$(git rev-parse HEAD)
N=5000          # use 50000 for the stress sample

{
  i=1
  while [ "$i" -le "$N" ]; do
    printf 'commit refs/heads/main\n'
    printf 'mark :%d\n' "$i"
    printf 'committer AKC Fixtures <fixtures@akc.invalid> %d +0000\n' $((1767225600 + i))
    printf 'data 18\nperf commit %06d\n' "$i"
    if [ "$i" -eq 1 ]; then
      printf 'from %s\n' "$BASE"
    else
      printf 'from :%d\n' $((i - 1))
    fi
    printf '\n'
    i=$((i + 1))
  done
} | git fast-import --quiet

git checkout -q -f main
printf 'commits=%s\n' "$(git rev-list --count main)"
```

Expected:

```text
commits=5001      # N + base
```

The command was smoke-tested with N=3; it produced a base commit plus three
fast-import commits with the fixed committer timestamp
`2026-01-01T00:00:0N +0000` (the epoch `1767225600` is 2026-01-01T00:00:00Z).

### Fallback: commit-by-commit loop

Use only when `git fast-import` is unavailable. It is much slower for 50k.

```sh
for i in $(seq 1 5000); do
  GIT_AUTHOR_NAME='AKC Fixtures' GIT_AUTHOR_EMAIL='fixtures@akc.invalid' \
  GIT_COMMITTER_NAME='AKC Fixtures' GIT_COMMITTER_EMAIL='fixtures@akc.invalid' \
  GIT_AUTHOR_DATE="$(date -u -d "@$((1767225600 + i))" '+%Y-%m-%dT%H:%M:%SZ')" \
  GIT_COMMITTER_DATE="$(date -u -d "@$((1767225600 + i))" '+%Y-%m-%dT%H:%M:%SZ')" \
    git commit -q --allow-empty -m "perf commit $(printf '%06d' "$i")"
done
```

`date -d` is GNU date (Linux/Git Bash). On BSD/macOS use `date -r`.

## 3. Verify the sample

```sh
cd /tmp/akc-large-repo
git rev-list --count main       # 5001 or 50001
git ls-files | wc -l            # 2000 (or 2001 with .env)
du -sh .
git log --format='%an <%ae> %aI %s' -n 3
```

For the history samples, copy or reflink the repository before running a
full-history measurement; do not checkout a second branch in the same working
tree.

## 4. Measurement use

- Head: clone with `--depth 1 --single-branch --no-checkout` (the scanner's
  own path) and scan the 2000-file / 100 MiB HEAD. Run 10 iterations, report
  P50/P95 wall time and peak RSS.
- Full history: clone as a bare full mirror, then invoke Kingfisher once with
  `--git-history full`; use `--kingfisher-timeout 600` for the 5k sample.
  Report wall time, coverage, partial rate, and peak RSS.
- Do not use this sample for a real Kingfisher run until M3; the 0.3.0
  baseline commands in `baseline.md` remain "待测" until an authorized
  environment is available.

## 5. Cleanup

```sh
rm -rf /tmp/akc-large-repo
```

The sample is not committed. It contains no real credentials; the optional
synthetic key is derived from a public seed and starts with `sk-proj-` +
`akcfixture-`.
