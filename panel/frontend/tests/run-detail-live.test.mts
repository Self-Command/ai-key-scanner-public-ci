import assert from "node:assert/strict"
import { afterEach, beforeEach, test } from "node:test"

import { api } from "../lib/api.ts"
import {
  foldRepositoryEvents,
  progressPercent,
  repositoryLiveState,
  repositoriesToCsv,
} from "../lib/run-repositories.ts"
import type { RunRepositoryEvent } from "../lib/run-repositories.ts"
import type { RunRepository } from "../lib/types.ts"

const calls: string[] = []
let originalFetch: typeof globalThis.fetch

beforeEach(() => {
  calls.length = 0
  originalFetch = globalThis.fetch
})

afterEach(() => {
  globalThis.fetch = originalFetch
})

function jsonResponse(body: unknown): Response {
  return new Response(JSON.stringify(body), {
    status: 200,
    headers: { "content-type": "application/json" },
  })
}

function event(
  seq: number,
  name: string,
  payload: Record<string, unknown>
): RunRepositoryEvent {
  return { id: seq, seq, event: name, payload }
}

function repoRow(overrides: Partial<RunRepository> = {}): RunRepository {
  return {
    repo: "acme/one",
    repo_id: 1,
    web_url: "https://gitee.com/acme/one",
    status: "discovered",
    stage: "discovered",
    source: "keyword",
    discovery_query: "openai key",
    created_at: "2026-01-01T00:00:00Z",
    stars: 12,
    forks: 3,
    branch: "",
    discovered_at: "2026-12-07T00:00:00Z",
    started_at: "",
    finished_at: "",
    duration_s: 0,
    raw: 0,
    fake: 0,
    survivors: 0,
    unique: 0,
    error: "",
    skip_reason: "",
    cleanup_state: "",
    last_event_seq: 1,
    ...overrides,
  }
}

test("run repository API sends the frozen query contract", async () => {
  globalThis.fetch = async (input) => {
    calls.push(String(input))
    return jsonResponse({
      items: [],
      total: 0,
      page: 1,
      page_size: 50,
      last_seq: 12,
      last_event_id: 99,
    })
  }

  await api.runRepositories("run-1", {
    page: 1,
    page_size: 50,
    state: "scanning",
    query: "acme",
  })

  assert.deepEqual(calls, [
    "/api/runs/run-1/repositories?page=1&page_size=50&state=scanning&query=acme",
  ])
})

test("repository events fold discovered, scanning, done, and cleanup", () => {
  const rows = foldRepositoryEvents(
    [],
    [
      event(10, "repo_discovered", {
        repo: "acme/one",
        repo_id: 1,
        source: "keyword",
        discovery_query: "openai key",
        stars: 12,
        forks: 3,
        created_at: "2026-01-01T00:00:00Z",
      }),
      event(11, "repo_scan_start", {
        repo: "acme/one",
        branch: "main",
        scan_scope: "head",
        stage: "head",
      }),
      event(12, "repo_scan_done", {
        repo: "acme/one",
        duration_s: 4.2,
        raw: 5,
        fake: 2,
        survivors: 3,
        unique: 2,
        cleanup_state: "pending",
      }),
      event(13, "repo_cleanup_done", {
        repo: "acme/one",
        residual: false,
        duration_ms: 40,
      }),
    ]
  )

  assert.equal(rows.length, 1)
  assert.equal(rows[0].repo, "acme/one")
  assert.equal(rows[0].status, "done")
  assert.equal(rows[0].stage, "cleanup")
  assert.equal(rows[0].branch, "main")
  assert.equal(rows[0].raw, 5)
  assert.equal(rows[0].fake, 2)
  assert.equal(rows[0].survivors, 3)
  assert.equal(rows[0].duration_s, 4.2)
  assert.equal(rows[0].cleanup_state, "done")
  assert.equal(rows[0].last_event_seq, 13)
})

test("duplicate and stale repository events do not add or downgrade rows", () => {
  const rows = foldRepositoryEvents(
    [],
    [
      event(20, "repo_discovered", { repo: "acme/one", source: "keyword" }),
      event(21, "repo_scan_done", {
        repo: "acme/one",
        raw: 2,
        fake: 1,
        survivors: 1,
      }),
      event(21, "repo_scan_done", {
        repo: "acme/one",
        raw: 2,
        fake: 1,
        survivors: 1,
      }),
      event(19, "repo_scan_start", { repo: "acme/one", branch: "old" }),
    ]
  )

  assert.equal(rows.length, 1)
  assert.equal(rows[0].status, "done")
  assert.equal(rows[0].survivors, 1)
  assert.equal(rows[0].last_event_seq, 21)
})

test("repo_queued sets queued without overwriting a terminal row", () => {
  const queued = foldRepositoryEvents(
    [],
    [
      event(25, "repo_discovered", { repo: "acme/one" }),
      event(26, "repo_queued", { repo: "acme/one" }),
    ]
  )
  assert.equal(queued[0].status, "queued")
  assert.equal(queued[0].stage, "queued")

  const terminal = foldRepositoryEvents(
    [],
    [
      event(27, "repo_discovered", { repo: "acme/two" }),
      event(28, "repo_scan_done", { repo: "acme/two" }),
      event(29, "repo_queued", { repo: "acme/two" }),
    ]
  )
  assert.equal(terminal[0].status, "done")
})

test("admission starts queued without depending on repo_queued", () => {
  const admitted = foldRepositoryEvents(
    [],
    [event(25, "repo_discovered", { repo: "acme/one" })]
  )
  assert.equal(admitted[0].status, "queued")
  assert.equal(admitted[0].stage, "queued")

  const scanning = foldRepositoryEvents(
    [],
    [
      event(26, "repo_discovered", { repo: "acme/two" }),
      event(27, "repo_scan_start", { repo: "acme/two" }),
    ]
  )
  assert.equal(scanning[0].status, "scanning")
})

test("repo_skipped keeps done/failed and projects discovery metadata", () => {
  const rows = foldRepositoryEvents(
    [],
    [
      event(60, "repo_discovered", { repo: "acme/done" }),
      event(61, "repo_scan_done", { repo: "acme/done" }),
      event(62, "repo_skipped", {
        repo: "acme/done",
        skip_reason: "late duplicate skip",
      }),
      event(63, "repo_discovered", { repo: "acme/failed" }),
      event(64, "repo_scan_done", {
        repo: "acme/failed",
        error: "clone failed",
      }),
      event(65, "repo_skipped", {
        repo: "acme/failed",
        skip_reason: "late duplicate skip",
      }),
      event(66, "repo_discovered", { repo: "acme/skipped" }),
      event(67, "repo_skipped", {
        repo: "acme/skipped",
        source: "keyword",
        discovery_query: "openai api key",
        query: "fallback query",
        skip_reason: "covered",
      }),
    ]
  )

  assert.equal(rows.find((row) => row.repo === "acme/done")?.status, "done")
  assert.equal(rows.find((row) => row.repo === "acme/failed")?.status, "failed")
  const skipped = rows.find((row) => row.repo === "acme/skipped")
  assert.equal(skipped?.status, "skipped")
  assert.equal(skipped?.source, "keyword")
  assert.equal(skipped?.discovery_query, "openai api key")
  assert.equal(skipped?.skip_reason, "covered")
})

test("failed scan can recover through retry or a new scan_start", () => {
  const retried = foldRepositoryEvents(
    [],
    [
      event(22, "repo_discovered", { repo: "acme/one" }),
      event(23, "repo_scan_done", {
        repo: "acme/one",
        error: "clone failed",
      }),
      event(24, "repo_retry", {
        repo: "acme/one",
        retry_count: 2,
      }),
    ]
  )
  assert.equal(retried[0].status, "scanning")
  assert.equal(retried[0].retry_count, 2)

  const restarted = foldRepositoryEvents(
    [],
    [
      event(25, "repo_discovered", { repo: "acme/two" }),
      event(26, "repo_scan_done", { repo: "acme/two", error: "network" }),
      event(27, "repo_scan_start", {
        repo: "acme/two",
        branch: "main",
        scan_scope: "history",
      }),
    ]
  )
  assert.equal(restarted[0].status, "scanning")
  assert.equal(restarted[0].error, "")
})

test("successful retry clears old error and late admission events do not downgrade", () => {
  const rows = foldRepositoryEvents(
    [],
    [
      event(70, "repo_discovered", { repo: "acme/one" }),
      event(71, "repo_scan_done", {
        repo: "acme/one",
        error: "clone failed",
      }),
      event(72, "repo_retry", { repo: "acme/one" }),
      event(73, "repo_scan_start", { repo: "acme/one" }),
      event(74, "repo_scan_done", { repo: "acme/one", error: "" }),
      event(75, "repo_discovered", { repo: "acme/one" }),
      event(76, "repo_queued", { repo: "acme/one" }),
    ]
  )

  assert.equal(rows[0].status, "done")
  assert.equal(rows[0].error, "")

  const scanning = foldRepositoryEvents(
    [],
    [
      event(77, "repo_discovered", { repo: "acme/two" }),
      event(78, "repo_scan_start", { repo: "acme/two" }),
      event(79, "repo_discovered", { repo: "acme/two" }),
      event(80, "repo_queued", { repo: "acme/two" }),
    ]
  )
  assert.equal(scanning[0].status, "scanning")
})

test("live events use snapshot row as the seed and preserve metadata", () => {
  const seed = repoRow({
    stars: 42,
    forks: 9,
    branch: "release",
    cleanup_state: "done",
    cleanup_ms: 12,
    files_scanned: 7,
    bytes_scanned: 1024,
    last_event_seq: 30,
  })
  const rows = foldRepositoryEvents(
    [],
    [
      event(31, "repo_scan_start", {
        repo: "acme/one",
        scan_scope: "head",
      }),
    ],
    [seed]
  )

  assert.equal(rows.length, 1)
  assert.equal(rows[0].stars, 42)
  assert.equal(rows[0].forks, 9)
  assert.equal(rows[0].branch, "release")
  assert.equal(rows[0].cleanup_state, "done")
  assert.equal(rows[0].cleanup_ms, 12)
  assert.equal(rows[0].files_scanned, 7)
  assert.equal(rows[0].bytes_scanned, 1024)
})

test("scan_status and explicit skip_reason produce skipped rows", () => {
  const rows = foldRepositoryEvents(
    [],
    [
      event(40, "repo_discovered", { repo: "acme/one" }),
      event(41, "repo_scan_done", {
        repo: "acme/one",
        scan_status: "skipped",
      }),
      event(42, "repo_discovered", { repo: "acme/two" }),
      event(43, "repo_scan_done", {
        repo: "acme/two",
        skip_reason: "same revision already covered",
      }),
    ]
  )

  assert.equal(rows.find((row) => row.repo === "acme/one")?.status, "skipped")
  assert.equal(rows.find((row) => row.repo === "acme/two")?.status, "skipped")
})

test("partial scan is not rendered as skipped and keeps cleanup pending", () => {
  const rows = foldRepositoryEvents(
    [],
    [
      event(44, "repo_discovered", { repo: "acme/one" }),
      event(45, "repo_scan_done", {
        repo: "acme/one",
        scan_status: "partial",
        skip_reason: "byte budget exhausted",
        partial_reasons: ["large repository"],
        cleanup_state: "pending",
        files_scanned: 12,
        bytes_scanned: 2048,
        retry_count: 1,
      }),
    ]
  )

  assert.equal(rows[0].status, "done")
  assert.equal(rows[0].stage, "partial")
  assert.equal(rows[0].scan_status, "partial")
  assert.deepEqual(rows[0].partial_reasons, [
    "large repository",
    "byte budget exhausted",
  ])
  assert.equal(rows[0].skip_reason, "")
  assert.equal(rows[0].cleanup_state, "pending")
  assert.equal(rows[0].files_scanned, 12)
  assert.equal(rows[0].bytes_scanned, 2048)
  assert.equal(rows[0].retry_count, 1)
})

test("cleanup failure is explicit and retry/skip events remain visible", () => {
  const rows = foldRepositoryEvents(
    [],
    [
      event(30, "repo_discovered", { repo: "acme/one" }),
      event(31, "repo_retry", {
        repo: "acme/one",
        stage: "retry",
        error: "temporary clone failure",
      }),
      event(32, "repo_skipped", {
        repo: "acme/one",
        skip_reason: "covered by full history",
      }),
      event(33, "repo_cleanup_failed", {
        repo: "acme/one",
        error: "cache is locked",
        residual: true,
      }),
    ]
  )

  assert.equal(rows[0].status, "skipped")
  assert.equal(rows[0].skip_reason, "covered by full history")
  assert.equal(rows[0].cleanup_state, "failed")
  assert.equal(rows[0].error, "temporary clone failure")
  assert.match(rows[0].cleanup_error ?? "", /cache is locked/)
})

test("cleanup_error is cleared after a clean residual-free cleanup", () => {
  const rows = foldRepositoryEvents(
    [],
    [
      event(50, "repo_discovered", { repo: "acme/one" }),
      event(51, "repo_scan_done", { repo: "acme/one", error: "scan failed" }),
      event(52, "repo_cleanup_failed", {
        repo: "acme/one",
        cleanup_error: "cache locked",
      }),
      event(53, "repo_cleanup_done", {
        repo: "acme/one",
        residual: false,
      }),
    ]
  )

  assert.equal(rows[0].error, "scan failed")
  assert.equal(rows[0].cleanup_state, "done")
  assert.equal(rows[0].cleanup_error, "")
})

test("progress percent is complete for completed and partial runs", () => {
  assert.equal(progressPercent("completed", 215, 500), 100)
  assert.equal(progressPercent("partial", 215, 500), 100)
  assert.equal(progressPercent("running", 215, 500), 43)
  assert.equal(progressPercent("running", 0, 0), 0)
})

test("short event silence stays live and long silence is labeled stale", () => {
  const now = Date.parse("2026-12-07T12:00:30Z")
  assert.equal(
    repositoryLiveState(true, true, "2026-12-07T12:00:16Z", now),
    "live"
  )
  assert.equal(
    repositoryLiveState(true, true, "2026-12-07T11:59:59Z", now),
    "stale"
  )
})

test("repository CSV export is escaped and contains no raw key fields", () => {
  const csv = repositoriesToCsv([
    repoRow({
      repo: 'acme/"quoted"',
      source: '=HYPERLINK("https://evil.test")',
      error: "line1\nline2",
    }),
  ])

  assert.match(csv, /^仓库,状态/)
  assert.match(csv, /"acme\/""quoted"""/)
  assert.match(csv, /"line1\nline2"/)
  assert.match(csv, /"'=HYPERLINK\(""https:\/\/evil\.test""\)"/)
  assert.doesNotMatch(csv, /raw_key/i)
})

test("500 repositories fold within the bounded live benchmark", () => {
  const events: RunRepositoryEvent[] = []
  for (let index = 0; index < 500; index += 1) {
    const repo = `bench/repo-${index}`
    events.push(event(index * 2 + 1, "repo_discovered", { repo }))
    events.push(event(index * 2 + 2, "repo_scan_start", { repo }))
  }

  const started = performance.now()
  const rows = foldRepositoryEvents([], events)
  const elapsed = performance.now() - started

  assert.equal(rows.length, 500)
  assert.ok(elapsed < 2_000, `500-repo fold took ${elapsed.toFixed(1)}ms`)
})
