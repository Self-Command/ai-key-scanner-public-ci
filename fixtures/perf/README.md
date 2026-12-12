# Performance fixtures (Task 0.4)

Supporting inputs for the performance work in Task 6.3. Nothing in this
directory is a real repository or a measurement result.

| file | purpose |
|---|---|
| `repos-1000.txt` | deterministic 1000-repository queue (synthetic `owner/repo` names) |
| `large-repo.md` | how to build the 2000-file / 100 MiB and 5k / 50k-commit large samples |
| `baseline.md` | 0.3.0 measurement commands and the record table (all rows marked "待测") |

## repos-1000.txt

1000 unique entries, 100 synthetic owners, ten repositories per owner:

```text
perf-owner-000/perf-0001
perf-owner-001/perf-0002
...
perf-owner-099/perf-0100
perf-owner-000/perf-0101
...
perf-owner-099/perf-1000
```

Every line has exactly two `/`-separated components, so it is accepted by the
0.3.0 `--repos-file` reader (one `owner/repo` per line, no comments needed).
The names are **synthetic**: use the list with a mock Gitee API, a local queue
harness, or after mapping each entry to an authorized repository. Do not expect
`https://gitee.com/perf-owner-000/perf-0001` to exist. Ten repositories per
owner keeps the queue usable under a per-owner cap of 10 or more.

Regenerate on Git Bash / Linux:

```sh
for i in $(seq 1 1000); do
  owner=$(printf 'perf-owner-%03d' $(((i - 1) % 100)))
  printf '%s/perf-%04d\n' "$owner" "$i"
done > fixtures/perf/repos-1000.txt
```

PowerShell:

```powershell
1..1000 | ForEach-Object {
  $owner = 'perf-owner-{0:d3}' -f (($_ - 1) % 100)
  '{0}/perf-{1:d4}' -f $owner, $_
} | Set-Content -Encoding ascii fixtures/perf/repos-1000.txt
```

The file is UTF-8 without BOM with LF line endings.

## Status

- `repos-1000.txt`: generated and checked (1000 unique lines, owner/repo shape).
- large-repo recipe: documented, not built in this task.
- 0.3.0 baseline: **not measured**; see `baseline.md`. Every unmeasured row is
  marked "待 M1 后补测" and contains no invented numbers.

No real Kingfisher run, Gitee request, or scanner run was performed for these
fixtures.
