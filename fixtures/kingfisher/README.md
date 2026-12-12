# Kingfisher stub and fixed JSON samples (Task 0.4)

This directory is a **test double** for Kingfisher v2.20.0. It is not a secret
scanner, performs no HTTP requests, and must never be pointed at a real
repository in a way that implies a real scan. The JSON shapes mirror what the
0.3.0 adapter (`kingfisher_scan.py`) consumes so the Rust history adapter
(Task 3.1/3.2) can be tested offline.

## Files

| path | purpose |
|---|---|
| `kingfisher-stub.cmd` | Windows executable stub (`cmd.exe` batch) |
| `kingfisher-stub.sh` | POSIX shell stub (Git Bash, Linux, macOS) |
| `samples/normal.json` | one document; one AI finding + one non-AI finding; coverage 32 blobs / 8192 bytes |
| `samples/timeout.json` | one document written before hanging; coverage 12 / 2048 |
| `samples/exit-nonzero.json` | valid-looking stdout that a correct adapter must **not** accept, because the stub exits 3 |
| `samples/invalid-json.json` | intentionally malformed JSON |
| `samples/duplicate-coverage.json` | two documents with the same coverage (max, not sum) and the same finding (dedupe) |

The AI key in the valid samples is synthetic:
`sk-proj-` + `akcfixture` + 24 hex characters, derived from the seed
`akc-fixture-v1|head-key-repo|settings`. It has never been usable and is not a
real credential. The non-AI finding is a PostgreSQL connection string with an
obvious non-credential userinfo value; it is skipped by the AI-rule filter
before key parsing.

## Stub protocol

The adapter builds a command shaped like:

```text
<stub> scan <repo-or-path> --no-validate --git-history full --format json ...
```

The stub ignores `scan`, the target path, and all Kingfisher flags. It chooses a
behavior in this order:

1. `AKC_KINGFISHER_STUB_MODE` environment variable.
2. An argument `--akc-stub-mode=<mode>` or `--mode=<mode>`.
3. A bare argument equal to a mode name.
4. Default: `normal`.

Supported modes: `normal`, `timeout`, `exit-nonzero`, `invalid-json`,
`duplicate-coverage`.

| env var | default | meaning |
|---|---|---|
| `AKC_KINGFISHER_STUB_MODE` | `normal` | behavior selector |
| `AKC_KINGFISHER_STUB_SLEEP` | `600` | timeout mode wait; on Windows this is the `ping -n` count (about N-1 seconds), on POSIX it is `sleep` seconds |
| `AKC_KINGFISHER_STUB_EXIT` | `3` | exit code for `exit-nonzero`; unknown modes always exit 64 |

Behavior:

| mode | stdout | stderr | exit |
|---|---|---|---|
| `normal` | `samples/normal.json` | empty | 0 |
| `timeout` | `samples/timeout.json`, then wait | empty | 0 if it ever finishes; tests must kill it first |
| `exit-nonzero` | `samples/exit-nonzero.json` | simulated failure line | 3 (or `AKC_KINGFISHER_STUB_EXIT`) |
| `invalid-json` | `samples/invalid-json.json` | empty | 0 |
| `duplicate-coverage` | `samples/duplicate-coverage.json` | empty | 0 |
| unknown | empty | unknown-mode line | 64 |

### Windows

```bat
set AKC_KINGFISHER_STUB_MODE=normal
fixtures\kingfisher\kingfisher-stub.cmd scan C:\tmp\repo --no-validate --git-history full --format json
```

PowerShell:

```powershell
$env:AKC_KINGFISHER_STUB_MODE = 'duplicate-coverage'
.\fixtures\kingfisher\kingfisher-stub.cmd scan C:\tmp\repo --no-validate --format json
```

Rust `std::process::Command` can execute the `.cmd` directly on Windows (the
std library handles the batch-file shell). If an adapter wraps with
`cmd /C`, the stub still works.

### Git Bash / POSIX

```sh
AKC_KINGFISHER_STUB_MODE=normal sh fixtures/kingfisher/kingfisher-stub.sh scan /tmp/repo --no-validate --format json
AKC_KINGFISHER_STUB_MODE=timeout AKC_KINGFISHER_STUB_SLEEP=600 sh fixtures/kingfisher/kingfisher-stub.sh scan /tmp/repo
```

The `.sh` stub can also be executed directly if the executable bit is set:
`./fixtures/kingfisher/kingfisher-stub.sh ...`. It uses only `cat`, `sleep`,
and shell built-ins.

## Expected adapter results

| mode | expected outcome |
|---|---|
| `normal` | success; 2 raw findings, 1 AI finding accepted, 1 non-AI skipped, **1 candidate**; coverage blobs=32, bytes=8192 |
| `timeout` | process killed by the adapter timeout; run/repo partial; **no completed coverage**; a candidate may be kept from the already-written document, but the run must not be projected as completed. Set a short `--kingfisher-timeout` (for example 1s) in tests; the stub waits 600s by default. |
| `exit-nonzero` | failure (`KINGFISHER_EXIT` / nonzero-exit path). The valid-looking stdout must be ignored: **0 candidates, no coverage**. |
| `invalid-json` | `KINGFISHER_INVALID_JSON`; **0 candidates, no coverage**. |
| `duplicate-coverage` | success; 2 raw findings / 2 AI findings, **1 candidate after dedupe**; coverage must be **max(32, 32) = 32**, not the sum 64, and bytes 8192, not 16384. |

The timeout sample deliberately includes parseable coverage (12/2048). A
correct adapter may observe it while streaming, but must never claim the
repository's full coverage or mark the run completed after a timeout.

## JSON stream shape

Kingfisher emits one or more top-level JSON objects. The samples are
whitespace-separated streams:

- `normal.json`, `timeout.json`, `exit-nonzero.json`: one object.
- `duplicate-coverage.json`: two objects.
- `invalid-json.json`: deliberately not parseable.

A Rust implementation should parse the stream document by document (for
example with `serde_json::Deserializer::from_str(&stdout).into_iter::<Value>()`
or a streaming reader), not call `serde_json::from_str` on the whole multi-doc
file.

Relevant fields:

```text
{
  "findings": [
    {
      "rule": {"id","name","title","description"},
      "finding": {
        "snippet", "path", "line", "confidence",
        "validate_command": "printf '%s' '<secret>'"
      },
      "git_metadata": {"commit": {"id","date","message"}}
    }
  ],
  "audit": {"repositories": [{"name", "stats": {"blobs_scanned","bytes_scanned"}}]},
  "blobs_scanned": 32,
  "bytes_scanned": 8192,
  "metadata": {"summary": {"blobs_scanned","bytes_scanned"}}
}
```

The adapter uses the last quoted token of `validate_command` as the secret
(`_extract_secret` in 0.3.0); if `validate_command` is absent, a whitespace-free
`snippet` of length at least 16 is used. The fixture always provides
`validate_command`.

Coverage is reported in three possible shapes:

- flat: top-level `blobs_scanned` / `bytes_scanned` (duplicate doc 1),
- per-repository: `audit.repositories[].stats` (normal),
- summary: `metadata.summary` (duplicate doc 2).

A single scan must take the **maximum** across all documents and locations;
summing double-counts (the duplicate sample would become 64/16384).

## Validation

All documents except `invalid-json.json` parse individually as UTF-8 JSON; the
`duplicate-coverage.json` stream contains exactly two documents. The samples
were checked with a JSON stream parser and with the coverage-taking-max rule.
No real Kingfisher binary is required and no network access is used.

## Notes for tests

1. Set the mode on the **child process** environment; do not rely on global
   shell state.
2. For timeout tests set both a short adapter timeout and (optionally) a
   shorter `AKC_KINGFISHER_STUB_SLEEP`; never run the default timeout mode
   without a kill path.
3. Treat stdout and stderr separately. On Windows PowerShell, redirecting a
   native command may transcode text; Rust tests reading the child pipes get
   the raw bytes.
4. Do not use these samples to test the built-in head scanner; they are
   Kingfisher JSON, not repository files.
