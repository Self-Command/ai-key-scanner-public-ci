"use client"

import { Activity, ChevronDown, Loader2, Radio, RefreshCw } from "lucide-react"
import { useEffect, useRef, useState } from "react"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card"
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select"
import { ErrorState } from "@/components/ui-kit"
import { api } from "@/lib/api"
import { eventLabels, formatDateTime, providerLabels } from "@/lib/labels"
import { cn } from "@/lib/utils"

type TimelineEvent = {
  id: number
  event: string
  payload: Record<string, unknown>
  created_at: string
}

const eventNames = [
  "pipeline_start",
  "discovery_progress",
  "discovery_done",
  "repo_discovered",
  "repo_queued",
  "repo_scan_start",
  "repo_scan_done",
  "repo_retry",
  "rate_limit_wait",
  "repo_skipped",
  "repo_cleanup_done",
  "repo_cleanup_failed",
  "finding",
  "pipeline_done",
  "discovery_error",
]

export function LiveConsole({
  runId,
  active,
}: {
  runId: string
  active: boolean
}) {
  const [events, setEvents] = useState<TimelineEvent[]>([])
  const [loading, setLoading] = useState(true)
  const [loadingMore, setLoadingMore] = useState(false)
  const [historyLastId, setHistoryLastId] = useState(0)
  const [hasMore, setHasMore] = useState(false)
  const [filter, setFilter] = useState("all")
  const [connected, setConnected] = useState(false)
  const [error, setError] = useState("")
  const lastId = useRef(0)
  const container = useRef<HTMLDivElement>(null)
  const seen = useRef(new Set<number>())

  function appendEvents(incoming: TimelineEvent[]) {
    const fresh = incoming.filter((item) => {
      if (!item.id || seen.current.has(item.id)) return false
      seen.current.add(item.id)
      lastId.current = Math.max(lastId.current, item.id)
      return true
    })
    if (fresh.length) {
      setEvents((current) =>
        [...current, ...fresh].sort((a, b) => a.id - b.id).slice(-3000)
      )
    }
    return fresh
  }

  async function loadHistory(afterId = 0, append = false) {
    if (append) setLoadingMore(true)
    else {
      setLoading(true)
      setError("")
    }
    try {
      const result = await api.runEvents(runId, afterId)
      const rows: TimelineEvent[] = result.items.map((item) => ({
        id: item.id,
        event: item.event,
        payload: item.payload,
        created_at: item.created_at,
      }))
      if (!append) {
        seen.current.clear()
        setEvents([])
        lastId.current = 0
      }
      appendEvents(rows)
      const nextLast = rows.length ? rows[rows.length - 1].id : afterId
      setHistoryLastId(nextLast)
      setHasMore(rows.length >= 500)
    } catch (exc) {
      setError(exc instanceof Error ? exc.message : "事件加载失败")
    } finally {
      setLoading(false)
      setLoadingMore(false)
    }
  }

  useEffect(() => {
    setEvents([])
    seen.current.clear()
    lastId.current = 0
    loadHistory(0).catch(() => setLoading(false))
  }, [runId])

  useEffect(() => {
    if (!active) {
      setConnected(false)
      return
    }
    let source: EventSource | null = null
    let timer: ReturnType<typeof setTimeout> | null = null
    let closed = false

    function connect() {
      if (closed) return
      source = new EventSource(
        `/api/runs/${runId}/events/stream?after_id=${lastId.current}`
      )
      source.onopen = () => setConnected(true)
      for (const name of eventNames) {
        source.addEventListener(name, (message) => {
          const event = message as MessageEvent
          try {
            const payload = JSON.parse(event.data) as Record<string, unknown>
            const id = Number(event.lastEventId || 0)
            if (id) {
              appendEvents([
                {
                  id,
                  event: name,
                  payload,
                  created_at: new Date().toISOString(),
                },
              ])
            }
          } catch {
            // Ignore a malformed stream frame and keep the channel alive.
          }
        })
      }
      source.onerror = () => {
        setConnected(false)
        source?.close()
        if (!closed) timer = setTimeout(connect, 1600)
      }
    }

    connect()
    return () => {
      closed = true
      setConnected(false)
      if (timer) clearTimeout(timer)
      source?.close()
    }
  }, [runId, active])

  useEffect(() => {
    if (active || !loading) return
    container.current?.scrollTo({ top: 0 })
  }, [events, active, loading])

  const filtered =
    filter === "all" ? events : events.filter((item) => item.event === filter)

  return (
    <Card>
      <CardHeader className="gap-3">
        <div className="flex flex-wrap items-start justify-between gap-3">
          <div>
            <CardTitle className="flex items-center gap-2 text-sm">
              <Activity className="size-4 text-primary" />
              实时事件时间线
            </CardTitle>
            <CardDescription>
              共 {events.length} 条事件
              {active
                ? connected
                  ? " · 实时连接中"
                  : " · 正在重连"
                : " · 历史事件"}
            </CardDescription>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <Select
              value={filter}
              onValueChange={(value) => value && setFilter(value)}
              items={[
                { value: "all", label: "全部事件" },
                ...eventNames.map((name) => ({
                  value: name,
                  label: eventLabels[name] ?? name,
                })),
              ]}
            >
              <SelectTrigger className="w-44" size="sm">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                <SelectItem value="all">全部事件</SelectItem>
                {eventNames.map((name) => (
                  <SelectItem key={name} value={name}>
                    {eventLabels[name] ?? name}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
            <Button
              variant="outline"
              size="sm"
              onClick={() => loadHistory(historyLastId, true)}
              disabled={loadingMore || !hasMore}
            >
              {loadingMore ? (
                <Loader2 className="size-4 animate-spin" />
              ) : (
                <RefreshCw className="size-4" />
              )}
              加载更多
            </Button>
            {active ? (
              <Badge variant="outline" className="gap-1">
                <Radio className="size-3 animate-pulse text-emerald-500" />
                实时
              </Badge>
            ) : null}
          </div>
        </div>
      </CardHeader>
      <CardContent>
        <div
          ref={container}
          className="max-h-[30rem] space-y-2 overflow-auto rounded-xl border bg-muted/20 p-3"
        >
          {error ? (
            <ErrorState
              message={error}
              onRetry={() => void loadHistory(0)}
            />
          ) : loading ? (
            <div className="flex h-40 items-center justify-center gap-2 text-sm text-muted-foreground">
              <Loader2 className="size-4 animate-spin" />
              正在加载事件…
            </div>
          ) : filtered.length === 0 ? (
            <div className="flex h-40 flex-col items-center justify-center gap-2 text-sm text-muted-foreground">
              <Activity className="size-5" />
              {events.length
                ? "当前筛选下没有事件"
                : "该任务尚未产生事件"}
            </div>
          ) : (
            filtered.map((item) => (
              <div
                key={item.id}
                className={cn(
                  "rounded-lg border bg-card px-3 py-2.5 text-sm shadow-sm",
                  item.event === "discovery_error" && "border-destructive/40",
                  item.event === "finding" && "border-emerald-500/30"
                )}
              >
                <details>
                  <summary className="flex cursor-pointer list-none flex-wrap items-center gap-2">
                    <Badge variant="outline">
                      {eventLabels[item.event] ?? item.event}
                    </Badge>
                    <span className="min-w-0 flex-1 text-sm">
                      {summarize(item)}
                    </span>
                    <span className="text-[11px] text-muted-foreground">
                      {item.created_at ? formatDateTime(item.created_at) : ""}
                    </span>
                    <ChevronDown className="size-3 text-muted-foreground" />
                  </summary>
                  <pre className="mt-2 max-h-48 overflow-auto rounded-lg bg-muted p-3 text-[11px] text-muted-foreground">
                    {JSON.stringify(item.payload, null, 2)}
                  </pre>
                </details>
              </div>
            ))
          )}
        </div>
      </CardContent>
    </Card>
  )
}

function summarize(item: TimelineEvent): string {
  const p = item.payload
  switch (item.event) {
    case "pipeline_start":
      return `流水线启动 · 创建时间窗口 ${String(p.since_days ?? "—")} 天`
    case "discovery_progress":
      return `发现中 · ${String(p.channel || p.stage || "query")} · ${String(p.query || "等待首个查询")} · 查询池 ${String(p.queries ?? 0)} · 已跑 ${String(p.queries_run ?? 0)} · 请求 ${String(p.requests ?? 0)} · 命中 ${String(p.hits ?? 0)} · 已发现 ${String(p.discovered ?? 0)}`
    case "discovery_done":
      return `发现完成 · 候选仓库 ${String(p.repos ?? p.discovered ?? "—")} 个`
    case "repo_discovered":
      return `发现仓库 ${String(p.repo ?? "—")} · ${String(p.source ?? "未知来源")}`
    case "repo_queued":
      return `${String(p.repo ?? "—")} 进入扫描队列`
    case "repo_scan_start":
      return `开始扫描 ${String(p.repo ?? "—")}`
    case "repo_scan_done":
      return `${String(p.repo ?? "—")} 完成 · 原始 ${String(p.raw ?? 0)} · 存活 ${String(p.survivors ?? 0)}${
        p.error ? ` · 错误：${String(p.error)}` : ""
      }`
    case "repo_retry":
      return `${String(p.repo ?? "—")} 重试 · ${String(p.error ?? p.reason ?? "准备重新扫描")}`
    case "rate_limit_wait":
      return `Gitee 限流等待 · ${String(p.wait_s ?? p.retry_after_s ?? "—")} 秒`
    case "repo_skipped":
      return `${String(p.repo ?? "—")} 跳过 · ${String(p.skip_reason ?? p.reason ?? "无需扫描")}`
    case "repo_cleanup_done":
      return `${String(p.repo ?? "—")} 缓存已清理${
        p.residual ? " · 仍有残留" : ""
      }`
    case "repo_cleanup_failed":
      return `${String(p.repo ?? "—")} 缓存清理失败 · ${String(p.error ?? "未知错误")}`
    case "finding":
      return `发现 Key · ${providerLabels[String(p.provider ?? "")] ?? String(p.provider ?? "未知厂商")} · ${String(p.repo ?? "")}/${String(p.path ?? "")}:${String(p.line ?? "")}`
    case "pipeline_done":
      return `流水线完成 · 仓库 ${String(p.repos ?? "—")} · 原始 ${String(p.raw ?? 0)} · 存活 ${String(p.survivors ?? 0)}`
    case "discovery_error":
      return `发现错误 · ${String(p.error ?? p.message ?? "未知错误")}`
    default:
      return JSON.stringify(p)
  }
}
