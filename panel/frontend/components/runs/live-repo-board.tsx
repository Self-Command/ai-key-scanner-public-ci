"use client"

import {
  AlertTriangle,
  CheckCircle2,
  ChevronRight,
  CircleDot,
  Clock3,
  Download,
  ExternalLink,
  History,
  Loader2,
  Pause,
  Play,
  Radio,
  RefreshCw,
  Search,
  SkipForward,
  Trash2,
  WifiOff,
  XCircle,
} from "lucide-react"
import {
  Fragment,
  memo,
  useCallback,
  useEffect,
  useMemo,
  useRef,
  useState,
} from "react"
import { toast } from "sonner"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card"
import { Input } from "@/components/ui/input"
import {
  Table,
  TableBody,
  TableCaption,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table"
import {
  EmptyState,
  ErrorState,
  FilterSelect,
  Pagination,
} from "@/components/ui-kit"
import { api } from "@/lib/api"
import {
  cleanupStateLabels,
  formatDate,
  formatDateTime,
  formatElapsedSeconds,
  repositorySourceLabels,
  repositoryStageLabels,
  repositoryStatusLabels,
} from "@/lib/labels"
import {
  foldRepositoryEvents,
  mergeRepositoryRows,
  repositoryElapsedSeconds,
  repositoryEventNames,
  repositoryLiveState,
  repositoryMatches,
  repositoryStatusOptions,
  repositoriesToCsv,
} from "@/lib/run-repositories"
import { cn } from "@/lib/utils"
import type { RunRepositoryEvent } from "@/lib/run-repositories"
import type { RunRepository } from "@/lib/types"

const PAGE_SIZE = 100
const MAX_LIVE_ROWS = PAGE_SIZE
const STREAM_BATCH_MS = 180
const SNAPSHOT_REFRESH_MS = 600
const TABLE_COLUMN_COUNT = 13

type ConnectionState = "connecting" | "connected" | "reconnecting" | "inactive"

function statusTone(status: string): string {
  switch (status) {
    case "scanning":
      return "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300"
    case "done":
      return "border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300"
    case "failed":
      return "border-destructive/30 bg-destructive/10 text-destructive"
    case "skipped":
      return "border-muted-foreground/30 bg-muted text-muted-foreground"
    case "queued":
      return "border-sky-500/30 bg-sky-500/10 text-sky-700 dark:text-sky-300"
    default:
      return "border-border bg-muted/50 text-muted-foreground"
  }
}

function StatusMark({ value }: { value: string }) {
  if (value === "scanning") {
    return <Loader2 className="size-3.5 animate-spin" />
  }
  if (value === "done") return <CheckCircle2 className="size-3.5" />
  if (value === "failed") return <XCircle className="size-3.5" />
  if (value === "skipped") return <SkipForward className="size-3.5" />
  if (value === "queued") return <Clock3 className="size-3.5" />
  return <CircleDot className="size-3.5" />
}

function RepositoryStatus({ value }: { value: string }) {
  return (
    <Badge variant="outline" className={cn("gap-1.5", statusTone(value))}>
      <StatusMark value={value} />
      {repositoryStatusLabels[value] ?? (value || "未知")}
    </Badge>
  )
}

function CleanupState({ value }: { value: string }) {
  if (!value) {
    return <span className="text-xs text-muted-foreground">—</span>
  }
  const failed = value === "failed"
  const pending = value === "pending"
  return (
    <Badge
      variant="outline"
      className={cn(
        "gap-1.5",
        failed && "border-destructive/30 bg-destructive/10 text-destructive",
        pending &&
          "border-amber-500/30 bg-amber-500/10 text-amber-700 dark:text-amber-300",
        value === "done" &&
          "border-emerald-500/30 bg-emerald-500/10 text-emerald-700 dark:text-emerald-300"
      )}
    >
      {failed ? (
        <AlertTriangle className="size-3.5" />
      ) : pending ? (
        <Clock3 className="size-3.5" />
      ) : (
        <Trash2 className="size-3.5" />
      )}
      {cleanupStateLabels[value] ?? value}
    </Badge>
  )
}

function liveBadge(
  active: boolean,
  connection: ConnectionState,
  lastEventAt: string | null,
  now: number
) {
  const state = repositoryLiveState(
    active,
    connection === "connected",
    lastEventAt,
    now
  )
  if (state === "ended") {
    return {
      label: "历史快照",
      icon: History,
      className: "text-muted-foreground",
    }
  }
  if (state === "reconnecting") {
    return {
      label: connection === "connecting" ? "正在连接事件流" : "事件流重连中",
      icon: WifiOff,
      className: "text-destructive",
    }
  }
  if (state === "waiting") {
    return {
      label: "已连接 · 等待事件",
      icon: Clock3,
      className: "text-amber-600 dark:text-amber-400",
    }
  }
  if (state === "stale") {
    return {
      label: "事件静默 · 连接正常",
      icon: AlertTriangle,
      className: "text-destructive",
    }
  }
  return {
    label: "实时",
    icon: Radio,
    className: "text-emerald-600 dark:text-emerald-400",
  }
}

function rowTestId(repo: string): string {
  return `repo-row-${repo.replace(/[^a-zA-Z0-9_-]/g, "-")}`
}

function detailsId(repo: string): string {
  return `repo-details-${repo.replace(/[^a-zA-Z0-9_-]/g, "-")}`
}

function updateScanningRegistry(
  current: Record<string, string>,
  rows: RunRepository[]
): Record<string, string> {
  const next = { ...current }
  for (const row of rows) {
    if (row.status === "scanning") next[row.repo] = "scanning"
    else delete next[row.repo]
  }
  return next
}

function LiveConnectionBadge({
  active,
  connection,
  lastEventAt,
}: {
  active: boolean
  connection: ConnectionState
  lastEventAt: string | null
}) {
  const [now, setNow] = useState(() => Date.now())

  useEffect(() => {
    setNow(Date.now())
    if (!active) return
    const timer = window.setInterval(() => setNow(Date.now()), 1_000)
    return () => window.clearInterval(timer)
  }, [active])

  const live = liveBadge(active, connection, lastEventAt, now)
  const LiveIcon = live.icon
  return (
    <Badge
      variant="outline"
      className={cn("gap-1.5", live.className)}
      data-testid="repo-live-state"
    >
      <LiveIcon className="size-3.5" />
      {live.label}
    </Badge>
  )
}

const LiveRepositoryDuration = memo(function LiveRepositoryDuration({
  row,
}: {
  row: RunRepository
}) {
  const [now, setNow] = useState(() => Date.now())

  useEffect(() => {
    setNow(Date.now())
    if (row.status !== "scanning") return
    const timer = window.setInterval(() => setNow(Date.now()), 1_000)
    return () => window.clearInterval(timer)
  }, [row.status])

  if (!row.started_at && row.duration_s <= 0) return <>—</>
  return <>{formatElapsedSeconds(repositoryElapsedSeconds(row, now))}</>
})

function formatBytes(value: number | undefined): string {
  const bytes = Number(value) || 0
  if (bytes < 1024) return `${bytes} B`
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`
  if (bytes < 1024 * 1024 * 1024) {
    return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`
  }
  return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GiB`
}

export const LiveRepoBoard = memo(function LiveRepoBoard({
  runId,
  active,
  currentRepo,
  onScanningChange,
  onLiveChange,
}: {
  runId: string
  active: boolean
  currentRepo?: string
  onScanningChange?: (repos: string[], hasSnapshotRows: boolean) => void
  onLiveChange?: (connected: boolean, lastEventAt: string | null) => void
}) {
  const [snapshotRows, setSnapshotRows] = useState<RunRepository[]>([])
  const [liveRows, setLiveRows] = useState<RunRepository[]>([])
  const [total, setTotal] = useState(0)
  const [page, setPage] = useState(1)
  const [query, setQuery] = useState("")
  const [debouncedQuery, setDebouncedQuery] = useState("")
  const [stateFilter, setStateFilter] = useState("all")
  const [loading, setLoading] = useState(true)
  const [refreshing, setRefreshing] = useState(false)
  const [exporting, setExporting] = useState(false)
  const [error, setError] = useState("")
  const [follow, setFollow] = useState(true)
  const [connection, setConnection] = useState<ConnectionState>("inactive")
  const [hasSnapshotRows, setHasSnapshotRows] = useState(false)
  const [snapshotCursorReady, setSnapshotCursorReady] = useState(false)
  const [scanningRegistry, setScanningRegistry] = useState<
    Record<string, string>
  >({})
  const [lastEventAt, setLastEventAt] = useState<string | null>(null)
  const [expanded, setExpanded] = useState<Set<string>>(() => new Set())

  const requestRef = useRef(0)
  const liveObservedRef = useRef(new Map<string, number>())
  const pendingEventsRef = useRef<RunRepositoryEvent[]>([])
  const pendingEventAtRef = useRef<string | null>(null)
  const flushTimerRef = useRef<number | null>(null)
  const snapshotRefreshTimerRef = useRef<number | null>(null)
  const lastEventIdRef = useRef(0)
  const seenEventIdsRef = useRef<Set<number>>(new Set())
  const sourceRef = useRef<EventSource | null>(null)
  const connectedOnceRef = useRef(false)
  const lastScanningStateRef = useRef("")
  const pageRef = useRef(page)
  const snapshotRowsRef = useRef(snapshotRows)
  const tableScrollRef = useRef<HTMLDivElement | null>(null)
  const frozenOrderRef = useRef<string[] | null>(null)
  const loadSnapshotRef = useRef<((quiet?: boolean) => Promise<void>) | null>(
    null
  )

  useEffect(() => {
    const timer = window.setTimeout(() => setDebouncedQuery(query.trim()), 300)
    return () => window.clearTimeout(timer)
  }, [query])

  useEffect(() => {
    setLiveRows([])
    liveObservedRef.current.clear()
  }, [runId, debouncedQuery, stateFilter, page])

  useEffect(() => {
    setHasSnapshotRows(false)
  }, [runId])

  useEffect(() => {
    pageRef.current = page
  }, [page])

  useEffect(() => {
    snapshotRowsRef.current = snapshotRows
  }, [snapshotRows])

  const loadSnapshot = useCallback(
    async (quiet = false) => {
      const request = ++requestRef.current
      const startedAt = Date.now()
      if (quiet) {
        setRefreshing(true)
      } else {
        setLoading(true)
      }
      setError("")
      try {
        const result = await api.runRepositories(runId, {
          page,
          page_size: PAGE_SIZE,
          state: stateFilter,
          query: debouncedQuery,
        })
        if (request !== requestRef.current) return
        setSnapshotRows(result.items)
        snapshotRowsRef.current = result.items
        setTotal(result.total)
        setScanningRegistry((current) =>
          updateScanningRegistry(current, result.items)
        )
        const snapshotCursor = result.last_event_id ?? 0
        if (lastEventIdRef.current === 0) {
          lastEventIdRef.current = snapshotCursor
        }
        setSnapshotCursorReady(true)
        if (result.total > 0 || result.items.length > 0) {
          setHasSnapshotRows(true)
        }
        const snapshotRepos = new Set(result.items.map((row) => row.repo))
        setLiveRows((current) =>
          current.filter(
            (row) =>
              !snapshotRepos.has(row.repo) ||
              (liveObservedRef.current.get(row.repo) ?? 0) > startedAt
          )
        )
        for (const [repo, observedAt] of liveObservedRef.current) {
          if (observedAt <= startedAt) liveObservedRef.current.delete(repo)
        }
      } catch (exc) {
        if (request !== requestRef.current) return
        setError(exc instanceof Error ? exc.message : "仓库流水加载失败")
      } finally {
        if (request === requestRef.current) {
          setLoading(false)
          setRefreshing(false)
        }
      }
    },
    [debouncedQuery, page, runId, stateFilter]
  )

  useEffect(() => {
    void loadSnapshot()
  }, [loadSnapshot])

  useEffect(() => {
    loadSnapshotRef.current = loadSnapshot
  }, [loadSnapshot])

  useEffect(() => {
    frozenOrderRef.current = null
  }, [debouncedQuery, page, stateFilter])

  useEffect(() => {
    function refreshWhenVisible() {
      if (document.visibilityState === "visible") void loadSnapshot(true)
    }
    function refreshWhenOnline() {
      void loadSnapshot(true)
    }
    document.addEventListener("visibilitychange", refreshWhenVisible)
    window.addEventListener("online", refreshWhenOnline)
    return () => {
      document.removeEventListener("visibilitychange", refreshWhenVisible)
      window.removeEventListener("online", refreshWhenOnline)
    }
  }, [loadSnapshot])

  useEffect(() => {
    lastEventIdRef.current = 0
    seenEventIdsRef.current.clear()
    connectedOnceRef.current = false
    pendingEventsRef.current = []
    pendingEventAtRef.current = null
    if (flushTimerRef.current) {
      window.clearTimeout(flushTimerRef.current)
      flushTimerRef.current = null
    }
    if (snapshotRefreshTimerRef.current) {
      window.clearTimeout(snapshotRefreshTimerRef.current)
      snapshotRefreshTimerRef.current = null
    }
    snapshotRowsRef.current = []
    frozenOrderRef.current = null
    setSnapshotRows([])
    setLiveRows([])
    setTotal(0)
    setLastEventAt(null)
    setScanningRegistry({})
    setExpanded(new Set())
    setHasSnapshotRows(false)
    setFollow(true)
    setError("")
    setSnapshotCursorReady(false)
  }, [runId])

  useEffect(() => {
    if (!active) setScanningRegistry({})
  }, [active])

  useEffect(() => {
    if (!active) {
      setConnection("inactive")
      return
    }
    if (!snapshotCursorReady) {
      setConnection("connecting")
      return
    }
    let closed = false
    let reconnectTimer: number | null = null

    function scheduleSnapshotRefresh() {
      if (snapshotRefreshTimerRef.current) return
      snapshotRefreshTimerRef.current = window.setTimeout(() => {
        snapshotRefreshTimerRef.current = null
        void loadSnapshotRef.current?.(true)
      }, SNAPSHOT_REFRESH_MS)
    }

    function flushEvents() {
      flushTimerRef.current = null
      const eventAt = pendingEventAtRef.current
      pendingEventAtRef.current = null
      if (eventAt) {
        setLastEventAt((current) =>
          !current || new Date(eventAt).getTime() >= new Date(current).getTime()
            ? eventAt
            : current
        )
      }
      const batch = pendingEventsRef.current.splice(0)
      if (!batch.length) return
      const updates = foldRepositoryEvents([], batch, snapshotRowsRef.current)
      if (updates.length) {
        setScanningRegistry((current) =>
          updateScanningRegistry(current, updates)
        )
      }
      if (pageRef.current > 1) {
        scheduleSnapshotRefresh()
        return
      }
      const snapshotRepos = new Set(
        snapshotRowsRef.current.map((row) => row.repo)
      )
      const newRepo = batch.some((event) => {
        const repo = String(event.payload?.repo ?? "")
        return (
          repo && !snapshotRepos.has(repo) && !liveObservedRef.current.has(repo)
        )
      })
      const observedAt = Date.now()
      for (const event of batch) {
        const repo = String(event.payload?.repo ?? "")
        if (repo) liveObservedRef.current.set(repo, observedAt)
      }
      setLiveRows((current) => {
        let next = foldRepositoryEvents(current, batch, snapshotRowsRef.current)
        if (next.length > MAX_LIVE_ROWS) next = next.slice(0, MAX_LIVE_ROWS)
        return next
      })
      if (newRepo) scheduleSnapshotRefresh()
    }

    function scheduleFlush() {
      if (flushTimerRef.current) return
      flushTimerRef.current = window.setTimeout(flushEvents, STREAM_BATCH_MS)
    }

    function connect() {
      if (closed) return
      setConnection(connectedOnceRef.current ? "reconnecting" : "connecting")
      const source = new EventSource(
        `/api/runs/${encodeURIComponent(runId)}/events/stream?after_id=${lastEventIdRef.current}`
      )
      sourceRef.current = source
      source.onopen = () => {
        if (!closed) {
          connectedOnceRef.current = true
          setConnection("connected")
        }
      }
      const streamEvents = new Set<string>([
        ...repositoryEventNames,
        "finding",
        "run_heartbeat",
        "discovery_progress",
        "pipeline_start",
        "pipeline_done",
      ])
      for (const name of streamEvents) {
        source.addEventListener(name, (message) => {
          const frame = message as MessageEvent<string>
          try {
            const payload = JSON.parse(frame.data) as Record<string, unknown>
            const id = Number(frame.lastEventId || 0)
            if (id > 0) {
              if (seenEventIdsRef.current.has(id)) return
              seenEventIdsRef.current.add(id)
              if (seenEventIdsRef.current.size > 5_000) {
                const oldest = seenEventIdsRef.current.values().next().value
                if (oldest !== undefined) {
                  seenEventIdsRef.current.delete(oldest)
                }
              }
            }
            if (id > 0)
              lastEventIdRef.current = Math.max(lastEventIdRef.current, id)
            const eventAt =
              typeof payload.ts === "string"
                ? payload.ts
                : typeof payload.event_ts === "string"
                  ? payload.event_ts
                  : null
            if (eventAt) {
              const current = pendingEventAtRef.current
              if (
                !current ||
                new Date(eventAt).getTime() >= new Date(current).getTime()
              ) {
                pendingEventAtRef.current = eventAt
              }
            }
            if (!(repositoryEventNames as readonly string[]).includes(name)) {
              scheduleFlush()
              return
            }
            pendingEventsRef.current.push({
              id,
              event: name,
              payload,
              created_at: eventAt ?? "",
            })
            scheduleFlush()
          } catch {
            // A malformed frame must not close the event stream.
          }
        })
      }
      source.onerror = () => {
        if (closed) return
        setConnection("reconnecting")
        source.close()
        reconnectTimer = window.setTimeout(connect, 1_600)
      }
    }

    connect()
    return () => {
      closed = true
      if (flushTimerRef.current) {
        window.clearTimeout(flushTimerRef.current)
        flushTimerRef.current = null
      }
      if (reconnectTimer) window.clearTimeout(reconnectTimer)
      if (snapshotRefreshTimerRef.current) {
        window.clearTimeout(snapshotRefreshTimerRef.current)
        snapshotRefreshTimerRef.current = null
      }
      sourceRef.current?.close()
      sourceRef.current = null
      setConnection("inactive")
    }
  }, [active, runId, snapshotCursorReady])

  useEffect(() => {
    onLiveChange?.(connection === "connected", lastEventAt)
  }, [connection, lastEventAt, onLiveChange])

  const mergedRows = useMemo(
    () => mergeRepositoryRows(snapshotRows, liveRows),
    [liveRows, snapshotRows]
  )
  const visibleRows = useMemo(
    () =>
      mergedRows.filter((row) =>
        repositoryMatches(row, stateFilter, debouncedQuery)
      ),
    [debouncedQuery, mergedRows, stateFilter]
  )
  const scanningRepos = useMemo(
    () => Object.keys(scanningRegistry).sort(),
    [scanningRegistry]
  )
  const scanningKey = scanningRepos.join("|")
  const snapshotRowsAvailable = hasSnapshotRows || mergedRows.length > 0
  const scanningStateKey = `${scanningKey}|${snapshotRowsAvailable}`
  useEffect(() => {
    if (lastScanningStateRef.current === scanningStateKey) return
    lastScanningStateRef.current = scanningStateKey
    onScanningChange?.(scanningRepos, snapshotRowsAvailable)
  }, [
    onScanningChange,
    scanningKey,
    scanningRepos,
    scanningStateKey,
    snapshotRowsAvailable,
  ])
  const scanningRow = useMemo(
    () =>
      visibleRows.find((row) => row.status === "scanning") ??
      visibleRows.find((row) => row.repo === currentRepo),
    [currentRepo, visibleRows]
  )
  const cleanupFailed = visibleRows.filter(
    (row) => row.cleanup_state === "failed"
  ).length
  const doneCount = visibleRows.filter((row) => row.status === "done").length
  const failedCount = visibleRows.filter(
    (row) => row.status === "failed"
  ).length
  const displayRows = useMemo(() => {
    const order = frozenOrderRef.current
    if (follow || !order) return visibleRows.slice(0, PAGE_SIZE)
    const positions = new Map(order.map((repo, index) => [repo, index]))
    return [...visibleRows]
      .sort((left, right) => {
        const leftIndex = positions.get(left.repo) ?? Number.MAX_SAFE_INTEGER
        const rightIndex = positions.get(right.repo) ?? Number.MAX_SAFE_INTEGER
        return leftIndex - rightIndex || left.repo.localeCompare(right.repo)
      })
      .slice(0, PAGE_SIZE)
  }, [follow, visibleRows])

  useEffect(() => {
    if (!follow || page !== 1 || !scanningRow) return
    tableScrollRef.current?.scrollTo({ top: 0, behavior: "smooth" })
  }, [follow, page, scanningRow?.repo])

  const scanningText = scanningRepos.length
    ? `${scanningRepos.slice(0, 3).join("、")}${
        scanningRepos.length > 3 ? `，另有 ${scanningRepos.length - 3} 个` : ""
      }`
    : ""
  const statusMessage = active
    ? scanningText || scanningRow
      ? `正在扫描 ${scanningText || scanningRow?.repo}${
          scanningRow
            ? `。首个可见仓库阶段 ${
                repositoryStageLabels[scanningRow.stage] ?? scanningRow.stage
              }`
            : ""
        }。本页 ${displayRows.length} 个仓库，完成 ${doneCount}，失败 ${failedCount}，清理失败 ${cleanupFailed}。${follow ? "正在跟随当前仓库。" : "自动跟随已暂停。"}`
      : `当前等待下一个扫描仓库。本页 ${displayRows.length} 个仓库，完成 ${doneCount}，失败 ${failedCount}，清理失败 ${cleanupFailed}。`
    : `任务已结束。本页 ${visibleRows.length} 个仓库，完成 ${doneCount}，失败 ${failedCount}，清理失败 ${cleanupFailed}。`

  function toggleFollow() {
    if (follow) {
      frozenOrderRef.current = visibleRows.map((row) => row.repo)
      setFollow(false)
      return
    }
    frozenOrderRef.current = null
    setFollow(true)
  }

  function changePage(nextPage: number) {
    pageRef.current = nextPage
    setPage(nextPage)
  }

  function toggleExpanded(repo: string) {
    setExpanded((current) => {
      const next = new Set(current)
      if (next.has(repo)) next.delete(repo)
      else next.add(repo)
      return next
    })
  }

  async function exportRows() {
    setExporting(true)
    try {
      const result = await api.runRepositories(runId, {
        page: 1,
        page_size: 500,
        state: stateFilter,
        query: debouncedQuery,
      })
      const csv = repositoriesToCsv(result.items)
      const url = URL.createObjectURL(
        new Blob(["\uFEFF", csv], { type: "text/csv;charset=utf-8" })
      )
      const link = document.createElement("a")
      link.href = url
      link.download = `run-${runId}-repositories.csv`
      document.body.appendChild(link)
      link.click()
      link.remove()
      window.setTimeout(() => URL.revokeObjectURL(url), 1_000)
      toast.success(`已导出 ${result.items.length} 个仓库`)
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "导出失败")
    } finally {
      setExporting(false)
    }
  }

  return (
    <Card>
      <CardHeader className="gap-3">
        <div className="flex flex-wrap items-start justify-between gap-3">
          <div>
            <CardTitle className="flex items-center gap-2 text-sm">
              <Search className="size-4 text-primary" />
              逐仓库实时流水
            </CardTitle>
            <CardDescription>
              首屏来自服务端快照，随后按 SSE
              事件批量合并；仅显示扫描生命周期字段，不读取 Key 内容。
            </CardDescription>
          </div>
          <LiveConnectionBadge
            active={active}
            connection={connection}
            lastEventAt={lastEventAt}
          />
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <div className="relative min-w-56 flex-1">
            <Search className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-muted-foreground" />
            <Input
              value={query}
              onChange={(event) => {
                setQuery(event.target.value)
                setPage(1)
              }}
              placeholder="搜索仓库、来源、关键词或错误"
              className="pl-8"
              aria-label="筛选仓库流水"
              data-testid="repo-filter-query"
              disabled={exporting}
            />
          </div>
          <FilterSelect
            value={stateFilter}
            onChange={(value) => {
              setStateFilter(value)
              setPage(1)
            }}
            allLabel="全部状态"
            options={repositoryStatusOptions}
            className="w-36"
            testId="repo-filter-state"
          />
          <Button
            variant="outline"
            size="sm"
            onClick={() => void loadSnapshot(true)}
            disabled={loading || refreshing}
          >
            {refreshing ? (
              <Loader2 className="size-4 animate-spin" />
            ) : (
              <RefreshCw className="size-4" />
            )}
            刷新
          </Button>
          <Button
            variant="outline"
            size="sm"
            onClick={toggleFollow}
            aria-pressed={!follow}
          >
            {follow ? (
              <Pause className="size-4" />
            ) : (
              <Play className="size-4" />
            )}
            {follow ? "暂停跟随" : "恢复跟随"}
          </Button>
          <Button
            variant="outline"
            size="sm"
            onClick={() => void exportRows()}
            disabled={exporting || loading || visibleRows.length === 0}
          >
            {exporting ? (
              <Loader2 className="size-4 animate-spin" />
            ) : (
              <Download className="size-4" />
            )}
            导出当前筛选
          </Button>
        </div>
        <div className="flex flex-wrap items-center gap-x-4 gap-y-1 text-[11px] text-muted-foreground">
          <span data-testid="repo-last-event" data-event-at={lastEventAt ?? ""}>
            最近事件：
            {lastEventAt ? formatDateTime(lastEventAt) : "尚无事件"}
          </span>
          <span>
            当前扫描：{currentRepo || scanningRow?.repo || "等待调度"}
          </span>
          <span>客户端最多保留 {MAX_LIVE_ROWS} 条实时叠加行</span>
        </div>
        <p
          role="status"
          aria-live="polite"
          aria-atomic="true"
          className="rounded-lg border border-border/70 bg-muted/30 px-3 py-2 text-xs text-muted-foreground"
          data-testid="repo-watch-summary"
        >
          {statusMessage}
        </p>
      </CardHeader>
      <CardContent className="space-y-3" aria-busy={loading}>
        {error ? (
          <ErrorState message={error} onRetry={() => void loadSnapshot()} />
        ) : loading ? (
          <RepositoryTableSkeleton />
        ) : visibleRows.length === 0 ? (
          <EmptyState
            title={
              query || stateFilter !== "all"
                ? "当前筛选下没有仓库"
                : "还没有仓库流水"
            }
            description={
              query || stateFilter !== "all"
                ? "调整搜索词或状态筛选后重试；不会把加载失败伪装成空结果。"
                : active
                  ? "等待发现层产生首个 repo_discovered 事件。"
                  : "该任务没有可折叠的仓库生命周期事件。"
            }
            icon={currentRepo ? Search : History}
            action={
              query || stateFilter !== "all" ? (
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() => {
                    setQuery("")
                    setStateFilter("all")
                    setPage(1)
                  }}
                >
                  清除筛选
                </Button>
              ) : undefined
            }
          />
        ) : (
          <div
            ref={tableScrollRef}
            className="max-h-[65vh] w-full overflow-auto"
          >
            <Table className="min-w-[1180px]">
              <TableCaption>
                逐仓库扫描流水；展开行可查看时间线与完整错误。
              </TableCaption>
              <TableHeader>
                <TableRow>
                  <TableHead className="w-10">展开</TableHead>
                  <TableHead>状态</TableHead>
                  <TableHead>仓库</TableHead>
                  <TableHead>分支</TableHead>
                  <TableHead>来源 / 关键词</TableHead>
                  <TableHead>创建时间</TableHead>
                  <TableHead>Stars / Forks</TableHead>
                  <TableHead>阶段</TableHead>
                  <TableHead>单仓耗时</TableHead>
                  <TableHead>扫描量 / 重试</TableHead>
                  <TableHead>原始 / 假 / 存活 / 唯一</TableHead>
                  <TableHead>清理</TableHead>
                  <TableHead className="min-w-48">错误 / 跳过</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {displayRows.map((row) => {
                  const isCurrent =
                    row.repo === currentRepo || row.status === "scanning"
                  const open = expanded.has(row.repo)
                  return (
                    <Fragment key={row.repo}>
                      <TableRow
                        data-testid={rowTestId(row.repo)}
                        data-current={isCurrent ? "true" : undefined}
                        className={cn(
                          isCurrent &&
                            "bg-primary/5 hover:bg-primary/10 data-[state=selected]:bg-primary/10"
                        )}
                      >
                        <TableCell>
                          <Button
                            variant="ghost"
                            size="icon-xs"
                            aria-expanded={open}
                            aria-controls={detailsId(row.repo)}
                            aria-label={`${open ? "收起" : "展开"} ${row.repo} 详情`}
                            onClick={() => toggleExpanded(row.repo)}
                          >
                            <ChevronRight
                              className={cn(
                                "transition-transform",
                                open && "rotate-90"
                              )}
                            />
                          </Button>
                        </TableCell>
                        <TableCell>
                          <RepositoryStatus value={row.status} />
                        </TableCell>
                        <TableCell className="max-w-64">
                          <a
                            href={row.web_url}
                            target="_blank"
                            rel="noreferrer"
                            className="inline-flex max-w-full items-center gap-1 font-medium hover:text-primary hover:underline"
                          >
                            <span className="truncate">{row.repo}</span>
                            <ExternalLink className="size-3 shrink-0" />
                          </a>
                          <div className="mt-0.5 text-[11px] text-muted-foreground">
                            {row.repo_id
                              ? `repo_id ${row.repo_id}`
                              : "repo_id —"}
                          </div>
                        </TableCell>
                        <TableCell>{row.branch || "—"}</TableCell>
                        <TableCell className="max-w-56 whitespace-normal">
                          <div>
                            {repositorySourceLabels[row.source] ??
                              (row.source || "—")}
                          </div>
                          <div className="line-clamp-2 text-[11px] text-muted-foreground">
                            {row.discovery_query || "无关键词"}
                          </div>
                        </TableCell>
                        <TableCell>{formatDate(row.created_at)}</TableCell>
                        <TableCell className="tabular-nums">
                          {row.stars.toLocaleString("zh-CN")} /{" "}
                          {row.forks.toLocaleString("zh-CN")}
                        </TableCell>
                        <TableCell>
                          <div>
                            {repositoryStageLabels[row.stage] ??
                              (row.stage || "—")}
                          </div>
                          <div className="text-[11px] text-muted-foreground">
                            {row.stage || "—"}
                          </div>
                        </TableCell>
                        <TableCell className="tabular-nums">
                          <LiveRepositoryDuration row={row} />
                        </TableCell>
                        <TableCell className="text-xs tabular-nums">
                          <div>{row.files_scanned ?? 0} 文件</div>
                          <div>{formatBytes(row.bytes_scanned)}</div>
                          <div className="text-muted-foreground">
                            重试 {row.retry_count ?? 0}
                          </div>
                        </TableCell>
                        <TableCell className="tabular-nums">
                          {row.raw} / {row.fake} / {row.survivors} /{" "}
                          {row.unique}
                        </TableCell>
                        <TableCell>
                          <CleanupState value={row.cleanup_state} />
                          {row.cleanup_ms ? (
                            <div className="mt-1 text-[11px] text-muted-foreground">
                              清理 {row.cleanup_ms} ms
                            </div>
                          ) : null}
                          {row.cleanup_error ? (
                            <div
                              className="mt-1 line-clamp-2 max-w-44 text-[11px] text-destructive"
                              title={row.cleanup_error}
                            >
                              {row.cleanup_error}
                            </div>
                          ) : null}
                        </TableCell>
                        <TableCell className="max-w-56 whitespace-normal">
                          {row.error ? (
                            <span
                              className="line-clamp-2 text-xs text-destructive"
                              title={row.error}
                            >
                              <AlertTriangle className="mr-1 inline size-3.5" />
                              {row.error}
                            </span>
                          ) : row.partial_reasons?.length ? (
                            <span
                              className="line-clamp-2 text-xs text-amber-700 dark:text-amber-300"
                              title={row.partial_reasons.join("；")}
                            >
                              部分扫描：{row.partial_reasons.join("；")}
                            </span>
                          ) : row.skip_reason ? (
                            <span className="line-clamp-2 text-xs text-muted-foreground">
                              跳过：{row.skip_reason}
                            </span>
                          ) : (
                            "—"
                          )}
                        </TableCell>
                      </TableRow>
                      {open ? (
                        <TableRow id={detailsId(row.repo)}>
                          <TableCell
                            colSpan={TABLE_COLUMN_COUNT}
                            className="bg-muted/20"
                          >
                            <div className="grid gap-4 px-8 py-2 sm:grid-cols-2 xl:grid-cols-4">
                              <Detail label="发现时间">
                                {formatDateTime(row.discovered_at)}
                              </Detail>
                              <Detail label="开始时间">
                                {formatDateTime(row.started_at)}
                              </Detail>
                              <Detail label="结束时间">
                                {formatDateTime(row.finished_at)}
                              </Detail>
                              <Detail label="唯一 Key">{row.unique}</Detail>
                              <Detail label="仓库链接">
                                <a
                                  href={row.web_url}
                                  target="_blank"
                                  rel="noreferrer"
                                  className="break-all text-primary hover:underline"
                                >
                                  {row.web_url}
                                </a>
                              </Detail>
                              <Detail label="跳过原因">
                                {row.skip_reason || "—"}
                              </Detail>
                              <Detail label="扫描状态">
                                {row.scan_status || "—"}
                              </Detail>
                              <Detail label="部分扫描原因">
                                {row.partial_reasons?.length
                                  ? row.partial_reasons.join("；")
                                  : "—"}
                              </Detail>
                              <Detail label="清理状态">
                                {cleanupStateLabels[row.cleanup_state] ??
                                  (row.cleanup_state || "—")}
                              </Detail>
                              <Detail label="清理错误">
                                {row.cleanup_error || "—"}
                              </Detail>
                              <Detail label="最近事件序号">
                                {row.last_event_seq || "—"}
                              </Detail>
                              <div className="sm:col-span-2 xl:col-span-4">
                                <div className="text-[11px] text-muted-foreground">
                                  阶段时间线
                                </div>
                                <ol className="mt-2 grid gap-2 text-xs sm:grid-cols-4">
                                  <TimelineStep
                                    label="发现"
                                    status={
                                      row.discovered_at ? "done" : "waiting"
                                    }
                                    time={row.discovered_at}
                                  />
                                  <TimelineStep
                                    label="开始扫描"
                                    status={row.started_at ? "done" : "waiting"}
                                    time={row.started_at}
                                  />
                                  <TimelineStep
                                    label="扫描结束"
                                    status={
                                      row.finished_at
                                        ? row.status === "failed"
                                          ? "failed"
                                          : "done"
                                        : row.status === "scanning"
                                          ? "active"
                                          : "waiting"
                                    }
                                    time={row.finished_at}
                                  />
                                  <TimelineStep
                                    label="缓存清理"
                                    status={
                                      row.cleanup_state === "failed"
                                        ? "failed"
                                        : row.cleanup_state === "done"
                                          ? "done"
                                          : row.cleanup_state === "pending"
                                            ? "active"
                                            : "waiting"
                                    }
                                    time={
                                      row.cleanup_ms
                                        ? `${row.cleanup_ms} ms`
                                        : ""
                                    }
                                  />
                                </ol>
                              </div>
                              <div className="sm:col-span-2 xl:col-span-4">
                                <div className="text-[11px] text-muted-foreground">
                                  Finding 摘要
                                </div>
                                <div className="mt-2 grid grid-cols-2 gap-2 text-xs sm:grid-cols-4 xl:grid-cols-7">
                                  <Detail label="原始候选">{row.raw}</Detail>
                                  <Detail label="假 Key">{row.fake}</Detail>
                                  <Detail label="存活">{row.survivors}</Detail>
                                  <Detail label="唯一">{row.unique}</Detail>
                                  <Detail label="文件">
                                    {row.files_scanned ?? 0}
                                  </Detail>
                                  <Detail label="字节">
                                    {formatBytes(row.bytes_scanned)}
                                  </Detail>
                                  <Detail label="重试">
                                    {row.retry_count ?? 0}
                                  </Detail>
                                </div>
                              </div>
                              <div className="sm:col-span-2 xl:col-span-4">
                                <div className="text-[11px] text-muted-foreground">
                                  错误详情
                                </div>
                                <pre className="mt-1 max-h-40 overflow-auto rounded-lg border bg-background p-3 text-xs whitespace-pre-wrap">
                                  {row.error || "（无错误）"}
                                </pre>
                              </div>
                            </div>
                          </TableCell>
                        </TableRow>
                      ) : null}
                    </Fragment>
                  )
                })}
              </TableBody>
            </Table>
          </div>
        )}
        <Pagination
          page={page}
          pageSize={PAGE_SIZE}
          total={total}
          onPageChange={changePage}
        />
      </CardContent>
    </Card>
  )
})

function Detail({
  label,
  children,
}: {
  label: string
  children: React.ReactNode
}) {
  return (
    <div className="min-w-0">
      <div className="text-[11px] text-muted-foreground">{label}</div>
      <div className="mt-1 text-xs break-words">{children}</div>
    </div>
  )
}

function TimelineStep({
  label,
  status,
  time,
}: {
  label: string
  status: "done" | "active" | "waiting" | "failed"
  time: string
}) {
  return (
    <li className="rounded-lg border bg-background/70 p-2.5">
      <div className="flex items-center gap-1.5 font-medium">
        {status === "done" ? (
          <CheckCircle2 className="size-3.5 text-emerald-500" />
        ) : status === "active" ? (
          <Loader2 className="size-3.5 animate-spin text-amber-500" />
        ) : status === "failed" ? (
          <XCircle className="size-3.5 text-destructive" />
        ) : (
          <Clock3 className="size-3.5 text-muted-foreground" />
        )}
        {label}
      </div>
      <div className="mt-1 text-[11px] text-muted-foreground">
        {time ? formatDateTime(time) : status === "active" ? "进行中" : "等待"}
      </div>
    </li>
  )
}

function RepositoryTableSkeleton() {
  return (
    <div className="overflow-hidden rounded-xl border">
      <Table className="min-w-[1180px]">
        <TableHeader>
          <TableRow>
            {Array.from({ length: TABLE_COLUMN_COUNT }, (_, index) => (
              <TableHead key={index}>
                <div className="h-3 w-16 animate-pulse rounded bg-muted" />
              </TableHead>
            ))}
          </TableRow>
        </TableHeader>
        <TableBody>
          {Array.from({ length: 6 }, (_, row) => (
            <TableRow key={row}>
              {Array.from({ length: TABLE_COLUMN_COUNT }, (_, cell) => (
                <TableCell key={cell}>
                  <div className="h-3 w-full min-w-10 animate-pulse rounded bg-muted" />
                </TableCell>
              ))}
            </TableRow>
          ))}
        </TableBody>
      </Table>
      <div className="flex items-center justify-center gap-2 border-t py-3 text-xs text-muted-foreground">
        <Loader2 className="size-3.5 animate-spin" />
        正在加载仓库快照…
      </div>
    </div>
  )
}
