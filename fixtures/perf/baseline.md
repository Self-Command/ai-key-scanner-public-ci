# 0.3.0 baseline: commands and record table

Status: **not measured**. This task did not have the 0.3.0 runtime, a Gitee
token, a licensed/authorized Kingfisher v2.20.0 binary, or the panel database
environment. Every numeric cell is intentionally `—` and every row says
"待测（待 M1 后补测）". Do not replace these with estimates, reconstructed
numbers, or numbers from another machine without updating the evidence column.

The baseline product is `gitee-key-scan 0.3.0` (inner commit `e2911a8`). The
Rust scanner must meet or beat these numbers on the same control set. The
validation layer has a separate baseline (`ai-key-scanner bab5024`); it is
outside this table.

## Environment to record once

| item | value to record |
|---|---|
| host / CPU / RAM / disk | |
| OS and kernel | |
| Git version | |
| 0.3.0 source commit | `e2911a8` (or the exact 0.3.0 tag) |
| Python version (measurement only) | 3.12.x |
| Kingfisher version / sha256 | v2.20.0 / |
| database | SQLite path and schema version |
| date (UTC) / operator | |
| sample commit(s) | base commit SHA from `large-repo.md` |

## Measurement protocol

1. Build the large sample with `large-repo.md`; record its size, file count and
   commit count.
2. Warm up once; discard the warm-up.
3. Run N=10 measured iterations (N=5 for the 50k sample), each with a fresh
   output directory and state DB.
4. Read duration from the tool's own report (`duration_seconds` in
   `report.json`) when available; otherwise measure wall time with
   `/usr/bin/time -v` or `Measure-Command`.
5. P50 = median; P95 = nearest-rank 95th percentile:
   sort the N durations and take index `ceil(0.95 * N) - 1` (0-based).
6. Peak RSS: Linux `/usr/bin/time -v` ("Maximum resident set size (kbytes)");
   Windows sample `WorkingSet64` of the process tree at 200 ms intervals and
   record the maximum.
7. Requests: read the tool/panel access log or the scenario's request counter;
   record total requests and the per-credential count for validation.
8. Save raw outputs under `reports/baseline-0.3.0/` (gitignored) and put the
   relative path plus a SHA-256 in the evidence column.

The numbers are machine-specific. They are only meaningful together with the
environment table and raw outputs.

## Commands

Set paths once:

```sh
BASE=/path/to/gitee-key-scan-at-e2911a8
LARGE=/tmp/akc-large-repo
OUT=/tmp/akc-baseline
KF=/path/to/kingfisher-v2.20.0
mkdir -p "$OUT"
```

### Head: 2000 files / about 100 MiB

0.3.0 `scan` accepts a local repository path and has `--head-only`:

```sh
cd "$BASE"
/usr/bin/time -v python -m gitee_key_scan scan \
  --repo "$LARGE" \
  --out "$OUT/head-01" \
  --max-blobs 100000 \
  --max-blob-bytes 2097152 \
  --head-only \
  --json \
  >"$OUT/head-01.stdout.json" 2>"$OUT/head-01.stderr.txt"
```

Repeat 10 times with `head-02` ... `head-10`. The report is written under
`--out` (`report.json`); `duration_seconds`, `blobs_scanned`, `bytes_scanned`
and survivor counts are read from it. The Windows equivalent is
`Measure-Command { python -m gitee_key_scan scan ... }`; sample RSS from
`Get-Process`.

The 1000-repository queue is `fixtures/perf/repos-1000.txt`. For a real
measurement each entry must map to an authorized repository; otherwise use a
mock Gitee API and record that fact. Queue throughput is `repos/min`, with
4 workers and the same `--max-blobs` limits.

### Full history: 5k commits, one Kingfisher call

Use a local `RepoInfo` JSON (`--repos-json`) whose `clone_url` points at the
large repo, or use a real Gitee `owner/repo` with a token. The point is one
Kingfisher invocation with `--git-history full`:

```sh
cd "$BASE"
/usr/bin/time -v python -m gitee_key_scan pipeline \
  --manual-only \
  --repos-file "$OUT/history-repos.txt" \
  --repos-json "$OUT/history-repos.json" \
  --scan-mode full-history \
  --kingfisher-bin "$KF" \
  --kingfisher-jobs 8 \
  --kingfisher-timeout 600 \
  --history-max-commits 0 \
  --out "$OUT/history-5k-01" \
  --state-db "$OUT/history-5k-01.db" \
  >"$OUT/history-5k-01.stdout.txt" 2>"$OUT/history-5k-01.stderr.txt"
```

Repeat 5 times for the 5k sample. For the optional 50k sample use the same
command with the 50k repository and record whether the run stayed under the
10-minute budget and under 1 GiB RSS. Record coverage and partial rate from the
report; never infer coverage from a killed process.

### Validation: authorized test endpoint only

```sh
cd "$BASE"
/usr/bin/time -v python -m gitee_key_scan validate \
  --input "$OUT/findings.csv" \
  --output "$OUT/validation.csv" \
  --timeout 6 \
  --concurrency 2 \
  >"$OUT/validate.stdout.txt" 2>"$OUT/validate.stderr.txt"
```

`findings.csv` must contain only synthetic keys. Point provider endpoints at a
local mock server (never a real provider) and record the mock's request log.
Measure credentials/minute, per-probe latency P50/P95, request count, and any
429/5xx retry counts.

### Ingest / panel

0.3.0 ingest is an **internal job** (`panel/backend/app/jobs/ingest.py`:
`ingest_events`, `ingest_candidates`, `ingest_artifacts`), not a public route.
Measure it in one of two ways and record which one was used:

1. **Run path:** start the 0.3.0 panel, create a run through the frozen
   `POST /api/runs` contract (see `fixtures/api`), and read the manager log
   timestamps around `ingest_events` and `ingest_artifacts` for a run whose
   `events.jsonl` has 10k lines.
2. **Unit-level path:** call `ingest_events(session, run_id, path, offset)`
   directly from a measurement harness against a copy of the 0.3.0 database,
   using a 10k-line `events.jsonl` and a 10k-row `candidates.csv`. Keep that
   harness outside the Rust repository; do not add Python to the deliverable.

Record wall time, rows/second, rows read from disk, and the DB file growth.
For the panel read rows, use the dataset sizes from the design (100k findings
for list P95, 200 SSE subscribers) and the frozen endpoint/pagination rules.
Record p50/p95/p99 and the exact query parameters.

## Record table

Every row is currently unmeasured. `N` is the planned number of measured
iterations; `—` means no value was measured.

| ID | metric | scenario / sample | P50 | P95 | RSS peak | requests | N | status | evidence |
|---|---|---|---|---|---|---|---|---|---|
| B1 | head wall time per repo | 2000 files / about 100 MiB | — | — | — | — | 10 | 待测（待 M1 后补测） | |
| B2 | repos/min | 1000 queue, 4 workers | — | — | — | — | 5 | 待测（待 M1 后补测） | |
| B3 | full-history wall time | 5k commits, one Kingfisher call | — | — | — | — | 5 | 待测（待 M1 后补测） | |
| B4 | full-history wall time / RSS | 50k commits (optional stress) | — | — | — | — | 5 | 待测（待 M1 后补测） | |
| B5 | validation throughput | authorized mock, 30 creds/min target | — | — | — | — | 5 | 待测（待 M1 后补测） | |
| B6 | validation probe latency | per-probe P95, 6 s timeout | — | — | — | — | 10 | 待测（待 M1 后补测） | |
| B7 | ingest 10k findings | internal ingest job (10k events/candidates) | — | — | — | — | 10 | 待测（待 M1 后补测） | |
| B8 | findings list latency | 100k findings, default page | — | — | — | — | 20 | 待测（待 M1 后补测） | |
| B9 | dashboard summary latency | 100k findings | — | — | — | — | 20 | 待测（待 M1 后补测） | |
| B10 | SSE fan-out | 200 subscribers | — | — | — | — | 5 | 待测（待 M1 后补测） | |
| B11 | head RSS | single large repo; 1000-repo peak | — | — | — | — | 10 | 待测（待 M1 后补测） | |

Summary: **已测 0 / 待测 11**. The table must stay empty until an authorized
environment is available and raw outputs are attached.

## Targets for comparison

From the design (M0 baseline freezes these after measurement):

| metric | target |
|---|---|
| head throughput | at least 1.5x 0.3.0; P50 <= 2.5 s/repo, P95 <= 6 s (2000 files / 100 MiB) |
| repos/min | at least 1.5x 0.3.0, 4 workers; first finding 40% sooner |
| full-history | 5k commits <= 10 min; coverage 100%; partial < 5%; RSS <= 1 GiB |
| validation | >= 30 credentials/min; probe P95 < 2 s; false INVALID = 0 |
| ingest | 10k findings <= 2 s; read <= 2 MiB/s; write >= 5000 rows/s |
| panel | findings P95 < 100 ms @100k; summary P95 < 60 ms; SSE 200 p99 < 500 ms |
| resources | head RSS <= 512 MiB; 1000-repo peak <= 1.5 GiB; 24h growth < 5% |

## Evidence log template

| date (UTC) | host | 0.3.0 commit | sample SHA | command | output path | SHA-256 |
|---|---|---|---|---|---|---|
| | | | | | | |

Do not paste measured values into this file until they are produced by the
commands above on a recorded host, with the raw output kept.

## Why not measured now

Task 0.4 only creates deterministic fixtures. It intentionally does **not** run
real Kingfisher, Gitee discovery, panel requests, or validation HTTP. The
0.3.0 Python environment is not part of the Rust deliverable and must not be
added to it; baseline collection belongs to the M1 measurement pass.
