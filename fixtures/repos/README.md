# Control repositories (Task 0.4)

Deterministic, small Git repositories for head-scan, full-history, fake-filter,
path-priority, and skip tests. They are **built on demand**; the generated
repositories contain synthetic keys and are never committed.

## Layout

```
fixtures/repos/
  README.md                     this file
  expected-candidates.json      machine-readable expectations
  .gitignore                    ignores .generated/
  scripts/
    generate.sh                 canonical generator (POSIX sh)
    generate.ps1                Windows wrapper (locates Git's bash.exe)
    verify.sh                   structural self-check (no scanner needed)
    verify.ps1                  Windows wrapper
  clean-repo/                   recipe: no key at HEAD or in history
  head-key-repo/                recipe: one synthetic key at HEAD
  history-key-repo/             recipe: clean HEAD; key in parent commit
  history-key-repo.history/     extra tree committed then removed
  fake-key-repo/                recipe: placeholders + test-fixture path
  binary-large-repo/            recipe: binary/oversize/node_modules samples
  .generated/                   build output (gitignored, created by generate)
```

The recipe directories are **not Git repositories** and deliberately contain
render tokens such as `@@AKC_KEY_HEAD@@` instead of keys. Do not scan the
recipes directly; always scan `.generated/<repo>`.

## Build

Windows (PowerShell 5.1+; Git for Windows required):

```powershell
.\fixtures\repos\scripts\generate.ps1 -Bundle
.\fixtures\repos\scripts\verify.ps1
```

Linux / macOS / Git Bash:

```sh
sh fixtures/repos/scripts/generate.sh --bundle
sh fixtures/repos/scripts/verify.sh
```

Options:

| option | meaning |
|---|---|
| `--out DIR` | output directory; default `fixtures/repos/.generated` |
| `--bundle` | also write `DIR/bundles/<repo>.bundle` via `git bundle create --all` |
| `--only REPO` | build a single repository |
| `--clean` | remove the output directory first |

Default output:

```
fixtures/repos/.generated/
  clean-repo/.git
  head-key-repo/.git
  history-key-repo/.git
  fake-key-repo/.git
  binary-large-repo/.git
  manifest.json                 per-repo HEAD, commit count, dates
  bundles/<repo>.bundle         only with --bundle
```

The generated `.git` directories are intentionally **not committed**. A nested
`.git` directory cannot be committed as ordinary files (Git records a gitlink),
so this fixture uses the `git bundle` alternative: the README and
`generate.sh --bundle` give the reproducible bundle command. To clone one:

```sh
git clone fixtures/repos/.generated/bundles/head-key-repo.bundle /tmp/head-key-repo
# or, without the bundle:
git clone --branch main fixtures/repos/.generated/head-key-repo /tmp/head-key-repo
```

### Reproducibility contract

- Every repository uses the `main` branch.
- Author and committer are fixed:
  `AKC Fixtures <fixtures@akc.invalid>`.
- Commit dates are fixed per repo (see each repo's README); no wall-clock time
  enters the object graph. Git prints these UTC timestamps with a trailing `Z`.
- Every repo contains `* -text` in `.gitattributes`; generation disables
  `core.autocrlf`, `core.safecrlf`, and `core.filemode`.
- Keys are derived from fixed seeds at generation time, not stored in the
  recipe files. Re-running the generator recreates the same commit SHAs on a
  given Git version; `manifest.json` records them.
- No network access is used.

## Key derivation

For every synthetic key:

```text
body   = first 24 lowercase hex characters of SHA-256(seed)
key    = prefix + body
```

| ref | seed | prefix | used by |
|---|---|---|---|
| `head` | `akc-fixture-v1|head-key-repo|settings` | constructed at run time: `s` + `k-proj-` | head-key-repo |
| `history` | `akc-fixture-v1|history-key-repo|legacy-env` | `sk-ant-api03-` (structured Anthropic prefix) | history-key-repo |
| `fake-test` | `akc-fixture-v1|fake-key-repo|test-fixture` | same Anthropic prefix | fake-key-repo |
| `binary-node` | `akc-fixture-v1|binary-large-repo|node-modules` | OpenAI project prefix | binary-large-repo |
| `binary-dist` | `akc-fixture-v1|binary-large-repo|dist` | OpenAI project prefix | binary-large-repo |
| `binary-vendor` | `akc-fixture-v1|binary-large-repo|vendor` | OpenAI project prefix | binary-large-repo |
| `binary-lock` | `akc-fixture-v1|binary-large-repo|lockfile` | OpenAI project prefix | binary-large-repo |
| `binary-oversize` | `akc-fixture-v1|binary-large-repo|oversize` | OpenAI project prefix | binary-large-repo |

Every derived value carries the literal segment `akcfixture` and is therefore
recognisably synthetic. **None of these values is a credential.** Do not point
them at a real provider; verification tests must use a mock server.

The placeholder values in `fake-key-repo` are assembled from obvious words
(`your`, `dummy`, `placeholder`) and are never generated as real-looking keys.
The exact rendered strings can be inspected after generation with
`git -C fixtures/repos/.generated/fake-key-repo grep -n 'API_KEY' HEAD`.

A one-liner to reproduce a key on Linux/Git Bash:

```sh
printf '%s' 'akc-fixture-v1|head-key-repo|settings' | sha256sum | cut -c1-24
```

Prepend the prefix from the table to get the value. Windows PowerShell:

```powershell
$sha = [System.Security.Cryptography.SHA256]::Create()
$body = ($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes('akc-fixture-v1|head-key-repo|settings')) |
         ForEach-Object { $_.ToString('x2') }) -join ''
$body.Substring(0, 24)
```

## Expected candidates

Raw = all candidates emitted by the scanner; survivors = those not dropped by
candidate policy. The 0.3.0 baseline's fake statuses are `PLACEHOLDER`,
`LIKELY_FAKE`, `INVALID_FORMAT`, `LOW_CONFIDENCE`; the Rust port adds
`candidate_class`/`key_verdict` labels but must not change the candidate set.

| repo | head raw | head survivors | history raw | key paths |
|---|---|---|---|---|
| `clean-repo` | 0 | 0 | 0 | none |
| `head-key-repo` | 1 | 1 | 1 (HEAD) | `config/settings.env:3` |
| `history-key-repo` | 0 | 0 | 1 | `deploy/legacy.env:3` (parent commit only) |
| `fake-key-repo` | 4 | 1 | 4 | 3 placeholders + 1 test-path key |
| `binary-large-repo` | 0 | 0 | 0 | all keys in skipped paths/files |

Per-repo details and exact provider/line/status tables are in each
`<repo>/README.md`. `expected-candidates.json` is the machine-readable source
for test assertions.

### Scan targets

- Head: `.generated/<repo>` as a local Git repository (or a `file://` URL).
- Full history: the same path/URL; use `--scan-mode full-history` / Kingfisher
  `--git-history full`.
- `history-key-repo`'s key is only in the parent commit; a head scan must return
  zero and a full-history scan must return one candidate with
  `scope=history`.

The fixture keys are compatible with the 0.3.0 `providers.py` rules: the
Anthropic values match `sk-ant-(api03|admin01)-...`; the OpenAI values match
`sk-(proj|svcacct|admin)-...`. The fake repo's placeholders match the generic
`sk-` rules through their surrounding labels and are rejected by the fake
filter (rather than never being detected).

## Verification without the scanner

`verify.sh` / `verify.ps1` checks the generated tree and history:

- branch, fixed author/email, fixed commit count and dates;
- clean-repo has no key-shaped value;
- head-key-repo key is exactly at `config/settings.env:3`;
- history-key-repo's key is absent from HEAD and present at
  `deploy/legacy.env:3` in the middle commit;
- fake placeholders are on the documented lines;
- binary sizes (2,097,153 and 4,096 bytes), NUL bytes, node_modules and vendor
  key samples;
- no `*.py` in any generated repository.

Expected output ends with `verify: all checks passed`.

## Notes for scanner tests

1. Generate once in a test setup (or use a pre-generated directory via
   `--out`); the generator is idempotent.
2. Pass the **generated** path to the scanner, not the recipe directory.
3. Treat `LIKELY_FAKE`/`PLACEHOLDER` as labels, not as permission to drop the
   candidate from the raw candidate set; the 0.3.0 semantics count them in
   `raw_candidates` and exclude them from survivors.
4. For full-history mode, use `history-key-repo`; a scanner that walks only
   HEAD must produce zero candidates there.
5. `binary-large-repo` is intentionally over the default 2 MiB file limit; do
   not raise `max_file_bytes` in tests that assert skip behavior.

## 0 Python

The fixture contains no `.py` files and no Python runtime dependency. The
generator is POSIX shell plus Git; the Windows wrapper only locates
`bash.exe`. This is checked by `verify.sh`.
