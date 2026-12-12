import type { RunRepository } from "@/lib/types"

export type RunRepositoryEvent = {
  id?: number
  seq?: number
  event: string
  payload?: Record<string, unknown>
  created_at?: string
}

export type RepositoryLiveState =
  "ended" | "reconnecting" | "waiting" | "live" | "stale"

export const repositoryEventNames = [
  "repo_discovered",
  "repo_scan_start",
  "repo_queued",
  "repo_scan_done",
  "repo_retry",
  "rate_limit_wait",
  "repo_skipped",
  "repo_cleanup_done",
  "repo_cleanup_failed",
] as const

const repositoryEventSet = new Set<string>(repositoryEventNames)
const scanFinalStatuses = new Set(["done", "skipped"])
const activeStatusPriority: Record<string, number> = {
  scanning: 0,
  queued: 1,
  discovered: 2,
}

export const repositoryStatusOptions = [
  { value: "discovered", label: "已发现" },
  { value: "queued", label: "排队中" },
  { value: "scanning", label: "扫描中" },
  { value: "done", label: "已完成" },
  { value: "failed", label: "失败" },
  { value: "skipped", label: "已跳过" },
]

export function isRepositoryEvent(event: string): boolean {
  return repositoryEventSet.has(event)
}

function text(value: unknown): string {
  return typeof value === "string" ? value : ""
}

function integer(value: unknown): number {
  const parsed = Number(value)
  return Number.isFinite(parsed) && parsed >= 0 ? Math.trunc(parsed) : 0
}

function decimal(value: unknown): number {
  const parsed = Number(value)
  return Number.isFinite(parsed) && parsed >= 0 ? parsed : 0
}

function boolean(value: unknown): boolean {
  return value === true || value === "true" || value === 1
}

function stringList(value: unknown): string[] {
  if (typeof value === "string" && value) return [value]
  if (!Array.isArray(value)) return []
  return value
    .map((item) => {
      if (typeof item === "string") return item
      if (item && typeof item === "object") {
        const object = item as Record<string, unknown>
        return text(object.reason ?? object.message ?? object.code)
      }
      return ""
    })
    .filter(Boolean)
}

export function repositoryEventSequence(event: RunRepositoryEvent): number {
  const payload = event.payload ?? {}
  return integer(event.seq) || integer(payload.seq)
}

function emptyRepository(repo: string, seq: number): RunRepository {
  return {
    repo,
    repo_id: null,
    web_url: `https://gitee.com/${repo}`,
    status: "queued",
    stage: "queued",
    source: "",
    discovery_query: "",
    created_at: "",
    stars: 0,
    forks: 0,
    branch: "",
    discovered_at: "",
    started_at: "",
    finished_at: "",
    duration_s: 0,
    raw: 0,
    fake: 0,
    survivors: 0,
    unique: 0,
    error: "",
    cleanup_error: "",
    retry_count: 0,
    cleanup_ms: 0,
    files_scanned: 0,
    bytes_scanned: 0,
    skip_reason: "",
    cleanup_state: "",
    last_event_seq: seq,
  }
}

function applyDiscovered(
  row: RunRepository,
  payload: Record<string, unknown>,
  createdAt: string
): void {
  if (payload.repo_id !== undefined && payload.repo_id !== null) {
    const repoId = integer(payload.repo_id)
    if (repoId) row.repo_id = repoId
  }
  row.source ||= text(payload.source)
  row.discovery_query ||= text(payload.discovery_query ?? payload.query)
  row.created_at ||= text(payload.created_at)
  row.stars ||= integer(payload.stars)
  row.forks ||= integer(payload.forks)
  row.branch ||= text(payload.branch ?? payload.default_branch)
  row.web_url =
    text(payload.web_url ?? payload.html_url) || `https://gitee.com/${row.repo}`
  row.discovered_at ||= createdAt
}

function applyScanStart(
  row: RunRepository,
  payload: Record<string, unknown>,
  createdAt: string
): void {
  row.branch ||= text(payload.branch ?? payload.ref)
  row.started_at ||= createdAt
  if (!scanFinalStatuses.has(row.status)) {
    if (row.status === "failed") {
      row.error = ""
      row.skip_reason = ""
    }
    if (row.status !== "scanning") {
      row.scan_status = ""
      row.partial_reasons = []
    }
    row.status = "scanning"
    row.stage = text(payload.stage ?? payload.scan_scope) || "scanning"
  }
}

function applyScanDone(
  row: RunRepository,
  payload: Record<string, unknown>,
  createdAt: string
): void {
  row.finished_at = createdAt || row.finished_at
  if (payload.duration_s !== undefined) {
    row.duration_s = decimal(payload.duration_s)
  }
  if (payload.raw !== undefined) row.raw = integer(payload.raw)
  if (payload.fake !== undefined) row.fake = integer(payload.fake)
  if (payload.survivors !== undefined) {
    row.survivors = integer(payload.survivors)
  }
  if (payload.unique !== undefined) row.unique = integer(payload.unique)
  if (payload.files_scanned !== undefined) {
    row.files_scanned = integer(payload.files_scanned)
  }
  if (payload.bytes_scanned !== undefined) {
    row.bytes_scanned = integer(payload.bytes_scanned)
  }
  if (payload.retry_count !== undefined) {
    row.retry_count = integer(payload.retry_count)
  }
  const cleanupState = text(payload.cleanup_state)
  if (cleanupState) row.cleanup_state = cleanupState
  const error = text(payload.error)
  row.error = error
  const skipReason = text(payload.skip_reason)
  const requestedStatus = text(payload.status)
  const scanStatus = text(payload.scan_status)
  const partialReasons = stringList(payload.partial_reasons)
  if (
    scanStatus === "partial" &&
    skipReason &&
    !partialReasons.includes(skipReason)
  ) {
    partialReasons.push(skipReason)
  }
  row.scan_status = scanStatus
  row.partial_reasons = partialReasons
  const skipped =
    scanStatus === "partial"
      ? false
      : scanStatus === "skipped" ||
        requestedStatus === "skipped" ||
        boolean(payload.skipped) ||
        (!scanStatus && Boolean(skipReason))
  row.status = error ? "failed" : skipped ? "skipped" : "done"
  row.skip_reason = skipped ? skipReason || row.skip_reason : ""
  row.stage = error
    ? "failed"
    : skipped
      ? "skipped"
      : scanStatus === "partial"
        ? "partial"
        : text(payload.stage) || "done"
}

function applyEvent(
  row: RunRepository,
  event: RunRepositoryEvent,
  seq: number
): void {
  const payload = event.payload ?? {}
  switch (event.event) {
    case "repo_discovered":
      applyDiscovered(row, payload, text(event.created_at))
      break
    case "repo_scan_start":
      applyScanStart(row, payload, text(event.created_at))
      break
    case "repo_queued":
      if (row.status === "discovered") {
        row.status = "queued"
        row.stage = text(payload.stage) || "queued"
      }
      break
    case "repo_scan_done":
      applyScanDone(row, payload, text(event.created_at))
      break
    case "repo_retry":
    case "rate_limit_wait": {
      if (scanFinalStatuses.has(row.status)) break
      row.status = "scanning"
      if (event.event === "repo_retry") {
        row.retry_count =
          integer(payload.retry_count) || (row.retry_count ?? 0) + 1
      }
      row.stage =
        text(payload.stage) ||
        (event.event === "repo_retry" ? "retry" : "rate_limit_wait")
      const error = text(payload.error)
      if (error) row.error = error
      row.scan_status = ""
      row.partial_reasons = []
      row.skip_reason = ""
      break
    }
    case "repo_skipped":
      row.source ||= text(payload.source)
      row.discovery_query ||= text(payload.discovery_query ?? payload.query)
      if (row.status !== "done" && row.status !== "failed") {
        row.status = "skipped"
        row.stage = text(payload.stage) || "skipped"
        row.skip_reason =
          text(payload.skip_reason ?? payload.reason) || row.skip_reason
      }
      break
    case "repo_cleanup_done":
      row.cleanup_state = boolean(payload.residual) ? "failed" : "done"
      row.cleanup_ms = integer(payload.duration_ms ?? payload.cleanup_ms)
      row.stage = text(payload.stage) || "cleanup"
      if (boolean(payload.residual)) {
        row.cleanup_error =
          text(payload.cleanup_error ?? payload.error) ||
          row.cleanup_error ||
          "清理后仍有残留"
      } else {
        row.cleanup_error = ""
      }
      break
    case "repo_cleanup_failed":
      row.cleanup_state = "failed"
      row.cleanup_ms = integer(payload.duration_ms ?? payload.cleanup_ms)
      row.stage = text(payload.stage) || "cleanup"
      row.cleanup_error =
        text(payload.cleanup_error ?? payload.error) ||
        row.cleanup_error ||
        "仓库缓存清理失败"
      break
    default:
      break
  }
  row.last_event_seq = Math.max(row.last_event_seq, seq)
}

export function foldRepositoryEvent(
  rows: RunRepository[],
  event: RunRepositoryEvent
): RunRepository[] {
  if (!isRepositoryEvent(event.event)) return rows
  const repo = text(event.payload?.repo)
  if (!repo) return rows
  const seq = repositoryEventSequence(event)
  const index = rows.findIndex((row) => row.repo === repo)
  if (index < 0) {
    const row = emptyRepository(repo, seq)
    applyEvent(row, event, seq)
    return sortRepositoryRows([...rows, row])
  }
  if (seq > 0 && seq <= rows[index].last_event_seq) return rows
  const next = { ...rows[index] }
  applyEvent(next, event, seq)
  const copy = [...rows]
  copy[index] = next
  return sortRepositoryRows(copy)
}

export function foldRepositoryEvents(
  rows: RunRepository[],
  incoming: RunRepositoryEvent[],
  seeds: RunRepository[] = []
): RunRepository[] {
  const live = new Map(rows.map((row) => [row.repo, row]))
  const seedRows = new Map(seeds.map((row) => [row.repo, row]))
  const ordered = incoming
    .map((event, index) => ({
      event,
      index,
      seq: repositoryEventSequence(event),
    }))
    .sort((left, right) => left.seq - right.seq || left.index - right.index)
  for (const item of ordered) {
    const event = item.event
    if (!isRepositoryEvent(event.event)) continue
    const repo = text(event.payload?.repo)
    if (!repo) continue
    const seq = repositoryEventSequence(event)
    const existing = live.get(repo) ?? seedRows.get(repo)
    if (existing && seq > 0 && seq <= existing.last_event_seq) continue
    const next = existing ? { ...existing } : emptyRepository(repo, seq)
    applyEvent(next, event, seq)
    live.set(repo, next)
  }
  return sortRepositoryRows([...live.values()])
}

export function sortRepositoryRows(rows: RunRepository[]): RunRepository[] {
  return [...rows].sort((left, right) => {
    const leftPriority = activeStatusPriority[left.status] ?? 3
    const rightPriority = activeStatusPriority[right.status] ?? 3
    return (
      leftPriority - rightPriority ||
      right.last_event_seq - left.last_event_seq ||
      left.repo.localeCompare(right.repo)
    )
  })
}

export function mergeRepositoryRows(
  snapshot: RunRepository[],
  live: RunRepository[]
): RunRepository[] {
  const rows = new Map<string, RunRepository>()
  for (const row of snapshot) rows.set(row.repo, row)
  for (const row of live) rows.set(row.repo, row)
  return sortRepositoryRows([...rows.values()]).slice(0, 500)
}

export function repositoryMatches(
  row: RunRepository,
  state: string,
  query: string
): boolean {
  if (state !== "all" && row.status !== state) return false
  const needle = query.trim().toLowerCase()
  if (!needle) return true
  return [row.repo, row.source, row.discovery_query, row.error, row.skip_reason]
    .join("\n")
    .toLowerCase()
    .includes(needle)
}

export function repositoryElapsedSeconds(
  row: RunRepository,
  nowMs: number
): number {
  if (row.status !== "scanning") return row.duration_s
  if (!row.started_at) return row.duration_s
  const started = new Date(row.started_at).getTime()
  if (Number.isNaN(started)) return row.duration_s
  return Math.max(row.duration_s, (nowMs - started) / 1000)
}

export function progressPercent(
  status: string,
  completed: number,
  target: number
): number {
  if (status === "completed" || status === "partial") return 100
  if (!Number.isFinite(target) || target <= 0) return 0
  return Math.min(100, Math.max(0, Math.round((completed / target) * 100)))
}

export function repositoryLiveState(
  active: boolean,
  connected: boolean,
  lastEventAt: string | null | undefined,
  nowMs: number,
  staleAfterMs = 30_000
): RepositoryLiveState {
  if (!active) return "ended"
  if (!connected) return "reconnecting"
  if (!lastEventAt) return "waiting"
  const eventMs = new Date(lastEventAt).getTime()
  if (Number.isNaN(eventMs)) return "waiting"
  return nowMs - eventMs > staleAfterMs ? "stale" : "live"
}

function csvCell(value: unknown): string {
  const original =
    value === null || value === undefined || value === "" ? "" : String(value)
  const raw = /^[=+\-@\t\r]/.test(original) ? `'${original}` : original
  return `"${raw.replaceAll('"', '""')}"`
}

export function repositoriesToCsv(rows: RunRepository[]): string {
  const header = [
    "仓库",
    "状态",
    "扫描状态",
    "阶段",
    "分支",
    "来源",
    "发现关键词",
    "创建时间",
    "Stars",
    "Forks",
    "开始时间",
    "结束时间",
    "耗时秒",
    "原始候选",
    "假Key",
    "存活",
    "唯一",
    "文件数",
    "字节数",
    "重试次数",
    "清理状态",
    "清理错误",
    "清理耗时毫秒",
    "跳过原因",
    "部分扫描原因",
    "错误",
  ]
  const lines = rows.map((row) =>
    [
      row.repo,
      row.status,
      row.scan_status ?? "",
      row.stage,
      row.branch,
      row.source,
      row.discovery_query,
      row.created_at,
      row.stars,
      row.forks,
      row.started_at,
      row.finished_at,
      row.duration_s,
      row.raw,
      row.fake,
      row.survivors,
      row.unique,
      row.files_scanned ?? 0,
      row.bytes_scanned ?? 0,
      row.retry_count ?? 0,
      row.cleanup_state,
      row.cleanup_error ?? "",
      row.cleanup_ms ?? 0,
      row.skip_reason,
      row.partial_reasons?.join("；") ?? "",
      row.error,
    ]
      .map(csvCell)
      .join(",")
  )
  return [header.join(","), ...lines].join("\n")
}
