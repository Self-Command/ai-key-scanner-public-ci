"use client"

import {
  AlertTriangle,
  CheckCircle2,
  Clock3,
  DatabaseZap,
  Loader2,
} from "lucide-react"
import { useEffect, useState } from "react"

import { Badge } from "@/components/ui/badge"
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card"
import { cn } from "@/lib/utils"
import type { RunProgress } from "@/lib/types"

type StageTone = "done" | "active" | "waiting" | "warning"

type Stage = {
  key: string
  label: string
  detail: string
  tone: StageTone
}

function count(value: unknown): number {
  const parsed = Number(value)
  return Number.isFinite(parsed) ? parsed : 0
}

function StageMark({ tone }: { tone: StageTone }) {
  if (tone === "active") {
    return <Loader2 className="size-4 animate-spin text-amber-500" />
  }
  if (tone === "done") {
    return <CheckCircle2 className="size-4 text-emerald-500" />
  }
  if (tone === "warning") {
    return <AlertTriangle className="size-4 text-destructive" />
  }
  return <Clock3 className="size-4 text-muted-foreground" />
}

export function RunStageRail({
  progress,
  active,
  lastEventAt,
  scanningRepos = [],
  scanningSnapshotLoaded = false,
}: {
  progress: RunProgress
  active: boolean
  lastEventAt?: string
  scanningRepos?: string[]
  scanningSnapshotLoaded?: boolean
}) {
  const [now, setNow] = useState(() => Date.now())

  useEffect(() => {
    setNow(Date.now())
    if (!active) return
    const timer = window.setInterval(() => setNow(Date.now()), 1_000)
    return () => window.clearInterval(timer)
  }, [active])

  const finished = Boolean(progress.finished)
  const discovered = count(progress.discovered)
  const started = count(progress.started)
  const completed = count(progress.completed)
  const failed = count(progress.failed)
  const pending = count(progress.validation_pending)
  const checking = count(progress.validation_checking)
  const done = count(progress.validation_done)
  const rawProgress = progress as Record<string, unknown>
  const cleanupDone = count(rawProgress.cleanup_done)
  const cleanupFailed = count(rawProgress.cleanup_failed)
  const cleanupPending = count(rawProgress.cleanup_pending)
  const discoveryDone =
    finished ||
    progress.discovery_stage === "done" ||
    progress.discovery_stage === "finished"
  const discoveryActive =
    active && !discoveryDone && Boolean(progress.discovery_query)
  const queueCount = Math.max(0, discovered - started)
  const scanningText = scanningRepos.length
    ? `${scanningRepos.slice(0, 3).join("、")}${
        scanningRepos.length > 3 ? `，另有 ${scanningRepos.length - 3} 个` : ""
      }`
    : active && !scanningSnapshotLoaded && progress.current_repo
      ? `${progress.current_repo}（旧数据）`
      : ""
  const lastEventMs = lastEventAt ? new Date(lastEventAt).getTime() : NaN
  const eventAgeS = Number.isFinite(lastEventMs)
    ? Math.max(0, Math.round((now - lastEventMs) / 1_000))
    : null
  const stale = active && eventAgeS !== null && eventAgeS > 30
  const noEvents = active && eventAgeS === null

  const stages: Stage[] = [
    {
      key: "discovery",
      label: "发现",
      detail:
        `查询池 ${count(progress.discovery_queries)} · 已跑 ${count(progress.discovery_queries_run)}` +
        ` · 命中 ${count(progress.discovery_hits)}`,
      tone: discoveryDone
        ? "done"
        : discoveryActive
          ? "active"
          : active
            ? "waiting"
            : "warning",
    },
    {
      key: "queue",
      label: "排队",
      detail: `已发现 ${discovered} · 待扫 ${queueCount} · 已开始 ${started}`,
      tone: queueCount
        ? active
          ? "active"
          : "waiting"
        : discovered
          ? "done"
          : "waiting",
    },
    {
      key: "scan",
      label: "扫描",
      detail:
        `完成 ${completed} · 失败 ${failed}` +
        (scanningText ? ` · 当前 ${scanningText}` : ""),
      tone: scanningText
        ? active
          ? "active"
          : "warning"
        : finished
          ? failed
            ? "warning"
            : "done"
          : active
            ? "waiting"
            : "warning",
    },
    {
      key: "cleanup",
      label: "清理",
      detail:
        cleanupDone || cleanupFailed || cleanupPending
          ? `已清理 ${cleanupDone} · 失败 ${cleanupFailed} · 待清理 ${cleanupPending}`
          : "逐仓库清理状态见下方流水",
      tone: cleanupFailed
        ? "warning"
        : cleanupPending
          ? active
            ? "active"
            : "waiting"
          : cleanupDone
            ? "done"
            : active
              ? "active"
              : "waiting",
    },
    {
      key: "validation",
      label: "验证与收尾",
      detail: `待验证 ${pending} · 验证中 ${checking} · 已完成 ${done}`,
      tone:
        pending + checking
          ? active
            ? "active"
            : "waiting"
          : finished
            ? "done"
            : active
              ? "waiting"
              : "warning",
    },
  ]

  return (
    <Card>
      <CardHeader className="gap-3">
        <div className="flex flex-wrap items-start justify-between gap-3">
          <div>
            <CardTitle className="flex items-center gap-2 text-sm">
              <DatabaseZap className="size-4 text-primary" />
              并行阶段轨道
            </CardTitle>
            <CardDescription>
              发现、扫描、清理和验证独立推进；任一层停止更新都可能表示任务停滞。
            </CardDescription>
          </div>
          <Badge variant="outline" className="gap-1.5">
            {stale ? (
              <AlertTriangle className="size-3.5 text-destructive" />
            ) : active ? (
              <Loader2
                className={cn(
                  "size-3.5 text-amber-500",
                  eventAgeS !== null && "animate-spin"
                )}
              />
            ) : (
              <CheckCircle2 className="size-3.5 text-muted-foreground" />
            )}
            {!active
              ? "任务已结束"
              : noEvents
                ? "等待首个事件"
                : stale
                  ? `事件静默 · ${eventAgeS} 秒无新事件`
                  : `最近事件 ${eventAgeS} 秒前`}
          </Badge>
        </div>
      </CardHeader>
      <CardContent>
        <div className="-mx-1 overflow-x-auto pb-1">
          <ol className="grid min-w-[760px] grid-cols-5 gap-2 px-1">
            {stages.map((stage, index) => (
              <li
                key={stage.key}
                aria-current={
                  active && stage.tone === "active" ? "step" : undefined
                }
                className={cn(
                  "rounded-xl border p-3",
                  stage.tone === "active" &&
                    "border-amber-500/35 bg-amber-500/5",
                  stage.tone === "done" &&
                    "border-emerald-500/25 bg-emerald-500/5",
                  stage.tone === "warning" &&
                    "border-destructive/25 bg-destructive/5"
                )}
              >
                <div className="flex items-center gap-2">
                  <StageMark tone={stage.tone} />
                  <span className="text-[11px] font-semibold tracking-wide text-muted-foreground">
                    0{index + 1}
                  </span>
                  <span className="text-sm font-medium">{stage.label}</span>
                  <span className="ml-auto text-[11px] text-muted-foreground">
                    {stage.tone === "done"
                      ? "完成"
                      : stage.tone === "active"
                        ? "进行中"
                        : stage.tone === "warning"
                          ? "需关注"
                          : "等待"}
                  </span>
                </div>
                <p className="mt-2 line-clamp-2 text-[11px] leading-5 text-muted-foreground">
                  {stage.detail}
                </p>
              </li>
            ))}
          </ol>
        </div>
      </CardContent>
    </Card>
  )
}
