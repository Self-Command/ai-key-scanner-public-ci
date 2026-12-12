# Performance record â€?M6 Task 6.3 (head scan)

Date: 2026-12-06 (Asia/Shanghai). Machine-specific numbers; reproduce with the
commands below on the same host class. No estimates are recorded as results.

## Environment

| item | value |
|---|---|
| host | Windows 11 ä¸“ä¸šå·¥ä½œç«™ç‰ˆ |
| CPU / RAM | Intel Core i7-11800H (8C/16T) / 15.8 GiB |
| Rust | 1.100.1 (release build, `lto="thin"`, `strip=true`) |
| Git | 2.56.0.windows.4 |
| Python (0.3.0 baseline) | 3.12.10 |
| 0.3.0 source | frozen `e2911a8`, materialized with `git archive e2911a8:src` |
| Rust binary | `target\release\akc-cli.exe` (9,179,648 bytes) |
| control repos | `fixtures/repos/.generated/{head-key-repo,fake-key-repo,clean-repo,history-key-repo}` |
| large sample | `%TEMP%\akc-large-repo`: 2000 files Ã— 50,000-byte text files, 20 groups Ã— 100, 95.4 MiB working tree, 1 commit `e824dcb` |

The sibling Python checkout is at `bab5024` / version `0.4.0`, not 0.3.0. All
0.3.0 measurements below use the pinned `e2911a8:src` extracted from that
repository. See `docs/VERIFICATION.md`.

Measurement protocol:

1. Warm-up: the first Rust run includes the OS file cache effect. For the small
   repositories all three measured runs are reported; the table uses the
   committed harness, which does not discard a warm-up.
2. Three runs per scanner/repository, fresh `--out` and `--state-db` each time.
3. Wall time is `Stopwatch`/`Instant` around process start to exit.
4. P50/P95 are nearest-rank: sort N=3, P50 = index 1, P95 = index 2 (the max).
5. RSS peak is the sampled peak working set of the **main process**. The
   committed harness samples with `tasklist` every ~100 ms; the large-sample
   harness sampled `WorkingSet64` every 25 ms. Short-lived `git` children are
   not included. Sample-based peaks are lower bounds.
6. Candidate counts come from the scanner's own artifacts
   (`summary.json` / `report.json`).

## Control repositories (committed harness)

Command:

```text
cargo test --release -p akc-cli --test perf -- --ignored --nocapture
```

Result: 1 passed in 14.65 s. `rust` = `target/release/akc-cli.exe scan --repo
<repo> --out <out> --state-db <db> --max-repos 1 --raw`; `0.3.0` = pinned Python
`scan --head-only --max-repos 1`. All runs exited 0 and produced the expected
raw/survivor counts.

| repo | scanner | wall ms (3 runs) | P50 ms | P95 ms | RSS peak | raw/survivors |
|---|---|---|---|---|---|---|
| head-key-repo | rust | 520.2, 508.9, 505.7 | 508.9 | 520.2 | 26.1 MiB | 1/1 |
| head-key-repo | 0.3.0 | 515.1, 656.7, 691.3 | 656.7 | 691.3 | 34.5 MiB | 1/1 |
| fake-key-repo | rust | 538.7, 534.9, 526.9 | 534.9 | 538.7 | 25.3 MiB | 4/1 |
| fake-key-repo | 0.3.0 | 672.0, 655.5, 506.9 | 655.5 | 672.0 | 33.1 MiB | 4/1 |
| clean-repo | rust | 506.0, 509.8, 510.9 | 509.8 | 510.9 | 25.2 MiB | 0/0 |
| clean-repo | 0.3.0 | 502.5, 532.2, 700.4 | 532.2 | 700.4 | 31.2 MiB | 0/0 |
| history-key-repo | rust | 527.1, 564.6, 540.0 | 540.0 | 564.6 | 25.5 MiB | 0/0 |
| history-key-repo | 0.3.0 | 511.8, 498.8, 507.0 | 507.0 | 511.8 | 34.5 MiB | 0/0 |

These repositories contain 3â€? blobs; most of the ~0.5 s is process start, git
clone of the fixture and artifact writes, not rule matching. They meet the
SPEC 12 latency budget (P50 â‰?.5 s, P95 â‰? s) and are below the 512 MiB head RSS
budget, but they cannot demonstrate a 1.5Ã— throughput improvement: the
Rust/Python P50 ratios are 0.775, 0.816, 0.958 and 1.065 (i.e. between 1.04Ã—
faster and 6% slower). The small-set comparison is dominated by fixed costs.

## Large sample: 2000 files / 95.4 MiB (pre-fix measurement)

The committed harness accepts `AKC_PERF_LARGE_REPO=<path>`; the numbers below
were produced with the equivalent PowerShell harness (same release binary and
`scan` arguments, `WorkingSet64` sampled every 25 ms) because the Python large
phase of the in-test harness exceeded the M6 time box. Command shape:

```text
target\release\akc-cli.exe scan --repo %TEMP%\akc-large-repo \
  --out <fresh-dir> --state-db <fresh-db> --max-repos 1 --raw
```

| scanner | wall ms (3 runs) | P50 ms | P95 ms | RSS peak | raw/survivors |
|---|---|---|---|---|---|
| rust | 64,229.9; 63,364.3; 64,237.5 | **64,229.9** | **64,237.5** | 27.4 MiB | 0/0 |
| 0.3.0 | not measured â€?still running after ~60 s (stopped) | å¾…æµ‹ | å¾…æµ‹ | â€?| â€?|

A single capped run (`--max-files 100`, same sample) took **3,952.4 ms** and
reported `status=partial`, `coverage_blobs=100`, `coverage_bytes=5,001,619`.
That run includes the clone/startup work, so the incremental cost is roughly
(64.2 s âˆ?clone/startup) / 1900 â‰?30 ms per 50 KB file. The exact split between
clone, git plumbing and rule matching was not profiled (time box).

## Fix (2026-12-06): boundary restart loop in rule matching

**Root cause.** `PatternProgram::scan` translates each frozen Python lookbehind
into a manual check: run `regex.find_at`, and when the character before the
match is in the lookbehind class, resume `find_at` one character later. The
large sample is 2000 files of one 50,000-byte run of `A`, so the five
anchorless class patterns (`[A-Fa-f0-9]{32}`, `[A-Fa-f0-9]{64}`,
`[base64]{32}`, `[base64]{40}`, `hex{24,32}\.base64{16,32}`) reject a start and
restart the regex at every byte of the run: ~50,000 `find_at` calls plus ~50,000
per-character `CharClass` regex calls per pattern per file (~250,000 restarts
per file). That, not the 18 pattern passes or git, was the 32 ms/file cost. The
other 13 patterns carry a literal anchor (`sk-`, `hf_`, `AIza`, ...) and match
through the regex crate's prefilter in one pass, so the "72 rules" count was
never the problem.

**Fix** (`crates/akc-rules/src/{boundary,engine}.rs`):

1. On a rejected leading boundary, find the first character outside the class
   with a single regex pass (`CharClass::next_outside`, compiled as `[^class]`)
   and resume after it. Every start inside the same class run fails the same
   look-behind, so the whole run collapses into one search; the body's first
   character is itself in the class for every frozen and custom pattern, so no
   valid start is skipped (a rule whose body starts outside the class falls
   back to the exact one-character step).
2. `CharClass::matches` uses a 128-entry ASCII membership table built at load
   time instead of compiling/running a one-character regex per check; the
   regex remains for non-ASCII (custom) classes.
3. Added `AKC_SCAN_TIMING=1` to `akc-scan`: per-repository per-stage wall time
   (`read`, `text_check`, `decode`, `rules`, `assemble`) printed to stderr
   (`akc-scan timing: ...`). Diagnostic only; nothing is written to results.

No candidate semantics changed: the resume position is the same one Python's
lookbehind scan reaches, and `cargo test -p akc-cli --release differential`
still reports 0 differences (see the test rows below).

### Large sample after the fix

Same sample, host and command shape; fresh `--out`/`--state-db` per run,
`AKC_SCAN_TIMING=1`:

| scanner | wall ms (3 runs) | P50 ms | P95 ms | RSS peak | raw/survivors |
|---|---|---|---|---|---|
| rust (fixed) | 2,145.5; 1,705.9; 1,647.1 | **1,705.9** | **2,145.5** | 27.8 MiB | 0/0 |

`coverage_blobs=2000`, `coverage_bytes=100,034,940` (95.4 MiB), `blobs_skipped=0`,
`partial=false`. Peak RSS was sampled with `WorkingSet64` every 25 ms on one run
(wall 1,691.3 ms), same method as the pre-fix row.

Cost breakdown (stderr `akc-scan timing`, P50 of the three runs; the `scan`
stage excludes process start, clone and artifact writes):

| stage | ms (P50 run) | share of scan | per file |
|---|---|---|---|
| rule matching + boundaries (`rules`) | 760.6 | 86.7 % | 0.38 ms |
| `cat-file` read (`read`) | 33.9 | 3.9 % | 0.017 ms |
| lossy UTF-8 decode (`decode`) | 25.0 | 2.8 % | 0.013 ms |
| text probe (`text_check`) | 7.8 | 0.9 % | 0.004 ms |
| classifier/line/dedup (`assemble`) | 0.0 | 0.0 % | â€?|
| list-tree/selection/result (unaccounted) | ~50.1 | 5.7 % | â€?|
| in-process scan total | 877.4 | 100 % | 0.44 ms |

Top 3 costs in the fixed build: rule matching 760.6 ms, cat-file read 33.9 ms,
lossy decode 25.0 ms. The remaining process wall (1,705.9 âˆ?891.9 = 814.0 ms)
is process start, the 0.53 s shallow clone and artifact writes; the first,
cold-cache run adds ~450 ms to that. `assemble` is zero on this sample because
it holds no candidates (the pre-fix control-repo runs show 3.8 ms for 1
candidate).

The five anchorless patterns are now the dominant residual: each is a full
lazy-DFA pass over the text (~95 MB per pattern), because nothing in the
pattern can be filtered by a literal. A future coarse prefilter over
class-run length could cut that further; it was not required to meet the
budget and was left out to keep the differential exact.

### Small control repos after the fix (spot check)

One run each with `AKC_SCAN_TIMING=1` (the committed 3-run harness was not
re-run in this time box; these are single runs, for regression checking only):

| repo | wall ms | scan ms | rules ms | read ms |
|---|---|---|---|---|
| head-key-repo | 414.2 | 75.5 | 0.6 | 26.6 |
| fake-key-repo | 448.0 | 74.0 | 0.7 | 27.9 |
| clean-repo | 397.1 | 63.8 | 0.2 | 28.5 |
| history-key-repo | 434.5 | 75.6 | 0.2 | 29.9 |

All are at or below the pre-fix 505â€?40 ms range, so the small-repository
cost (process start + clone + artifact writes) did not regress.

### Tests for the fix

```text
cargo test -p akc-rules --release                       14 + 4 + 4 + 1 passed
cargo test -p akc-scan --release                        38 + 11 + 8 + 15 + 2 passed
cargo test -p akc-cli --release differential -- --nocapture
  differential: OK â€?5 candidate rows across 4 repositories matched the
  0.3.0 baseline on all 17 columns; 20 summary counters matched
```

The differential gate ran against the pinned 0.3.0 baseline (`python`), not a
skip.

## Budget verdict (SPEC Â§12, head row)

| metric | budget | measured | verdict |
|---|---|---|---|
| P50 per repo, 2000 files / ~100 MiB | â‰?.5 s | 1.71 s | **PASS** |
| P95 per repo, 2000 files / ~100 MiB | â‰? s | 2.15 s | **PASS** |
| head RSS | â‰?12 MiB | 25.2â€?7.8 MiB | PASS |
| throughput vs 0.3.0 | â‰?.5Ã— | control set 0.94â€?.29Ã—; large unmeasured | **not demonstrated** |

The large-sample blocker is resolved: 64.23 s â†?1.71 s P50 (37.7Ã— faster),
with the same candidate set (0/0), the same counters (2000 blobs / 95.4 MiB)
and an unchanged RSS envelope. The remaining budget gap is the throughput row:
the control set is still dominated by ~0.4 s of fixed process/clone cost, and
no 0.3.0 large-sample run exists to compare against, so â‰?.5Ã— is not claimed.

## Reproduce

```text
# build
cargo build --release -p akc-cli

# control rows (Rust + pinned 0.3.0)
cargo test --release -p akc-cli --test perf -- --ignored --nocapture

# large sample (see fixtures/perf/large-repo.md for the recipe)
$env:AKC_PERF_LARGE_REPO = "$env:TEMP\akc-large-repo"
# then either use the committed harness, or the same scan command with a
# Stopwatch + WorkingSet64 sampler as described above.

# 0.3.0 control rows
$env:PYTHONPATH = "<e2911a8 checkout>\src"
python -m gitee_key_scan scan --repo <repo> --out <out> --head-only \
  --max-repos 1 --work-dir <work>
```

The large sample was generated locally for this record and is not committed.
`fixtures/perf/baseline.md` remains the frozen 0.3.0 record table; its other
rows (1000-repository queue, full history, validation, panel) stay **å¾…æµ‹**.
