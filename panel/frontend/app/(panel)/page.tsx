"use client"

import {
  Activity,
  Archive,
  ArrowRight,
  KeyRound,
  LayoutDashboard,
  RefreshCw,
  ShieldCheck,
  Warehouse,
} from "lucide-react"
import Link from "next/link"
import { useEffect, useState } from "react"

import { CoverageSummary, DashboardCharts } from "@/components/dashboard/charts"
import { Button } from "@/components/ui/button"
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card"
import {
  EmptyState,
  ErrorState,
  LoadingState,
  MetricCard,
  PageHeader,
  StatusBadge,
} from "@/components/ui-kit"
import { LiveDuration } from "@/components/runs/live-duration"
import { useRealtimeRefresh } from "@/components/realtime-provider"
import { api } from "@/lib/api"
import {
  findingOutcomeLabels,
  formatDateTime,
  providerLabels,
  runStatusLabels,
  scanModeLabels,
  shortId,
} from "@/lib/labels"
import type { DashboardSummary, Finding, Run, Timeseries } from "@/lib/types"

export default function DashboardPage() {
  const [summary, setSummary] = useState<DashboardSummary | null>(null)
  const [timeseries, setTimeseries] = useState<Timeseries[]>([])
  const [runs, setRuns] = useState<Run[]>([])
  const [findings, setFindings] = useState<Finding[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState("")

  function load(silent = false) {
    if (!silent) setLoading(true)
    setError("")
    Promise.all([
      api.dashboard(),
      api.timeseries(),
      api.runs({ page_size: 6 }),
      api.findings({ page_size: 6 }),
    ])
      .then(([summaryData, series, runPage, findingPage]) => {
        setSummary(summaryData)
        setTimeseries(series.items)
        setRuns(runPage.items)
        setFindings(findingPage.items)
      })
      .catch((exc) =>
        setError(exc instanceof Error ? exc.message : "仪表盘加载失败")
      )
      .finally(() => {
        if (!silent) setLoading(false)
      })
  }

  useEffect(load, [])
  useRealtimeRefresh(
    [
      "run.status",
      "run.event",
      "run.progress",
      "finding.updated",
      "validation.updated",
      "settings.updated",
    ],
    () => load(true),
    400
  )

  return (
    <div className="space-y-6">
      <PageHeader
        icon={LayoutDashboard}
        title="仪表盘"
        description="集中查看扫描任务、暴露面、验证结果和覆盖状态。"
        actions={
          <>
            <Button
              variant="outline"
              size="sm"
              onClick={() => load()}
              disabled={loading}
            >
              <RefreshCw
                className={loading ? "size-4 animate-spin" : "size-4"}
              />
              刷新数据
            </Button>
            <Button size="sm" render={<Link href="/runs" />}>
              新建扫描
              <ArrowRight className="size-4" />
            </Button>
          </>
        }
      />

      {error ? <ErrorState message={error} onRetry={load} /> : null}
      {loading && !summary ? <LoadingState label="正在汇总安全态势…" /> : null}

      {summary ? (
        <>
          <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-3 2xl:grid-cols-6">
            <MetricCard
              icon={Activity}
              label="扫描任务"
              value={summary.runs_total}
              hint="全部历史任务"
            />
            <MetricCard
              icon={RefreshCw}
              label="活动任务"
              value={summary.active_runs}
              hint="排队 / 运行 / 停止中"
              tone="text-amber-500"
            />
            <MetricCard
              icon={KeyRound}
              label="命中总数"
              value={summary.findings_total}
              hint="包含假 Key 与低置信度"
              tone="text-violet-500"
            />
            <MetricCard
              icon={ShieldCheck}
              label="存活 Key"
              value={summary.survivors}
              hint="通过基础假 Key 过滤"
              tone="text-emerald-500"
            />
            <MetricCard
              icon={Archive}
              label="有效 Key"
              value={summary.valid}
              hint={`验证记录 ${summary.validations_total ?? 0} 条`}
              tone="text-sky-500"
            />
            <MetricCard
              icon={Warehouse}
              label="仓库总数"
              value={summary.repositories_total ?? 0}
              hint="已进入仓库注册表"
              tone="text-orange-500"
            />
          </div>

          <DashboardCharts timeseries={timeseries} summary={summary} />

          <div className="grid gap-4 xl:grid-cols-2">
            <Card>
              <CardHeader className="flex flex-row items-center justify-between">
                <div>
                  <CardTitle className="text-sm">最近扫描任务</CardTitle>
                  <CardDescription>最新任务状态和耗时</CardDescription>
                </div>
                <Button
                  variant="ghost"
                  size="sm"
                  render={<Link href="/runs" />}
                >
                  全部任务
                  <ArrowRight className="size-3.5" />
                </Button>
              </CardHeader>
              <CardContent className="space-y-2">
                {runs.length === 0 ? (
                  <EmptyState
                    title="暂无扫描任务"
                    description="从“扫描任务”页面创建首个任务"
                  />
                ) : (
                  runs.map((run) => (
                    <Link
                      key={run.id}
                      href={`/runs/${run.id}`}
                      className="flex flex-wrap items-center gap-3 rounded-lg border bg-card/60 px-3 py-2.5 transition-colors hover:bg-muted/50"
                    >
                      <span className="font-mono text-xs font-medium">
                        {shortId(run.id, 10)}
                      </span>
                      <StatusBadge
                        value={run.status}
                        labels={runStatusLabels}
                      />
                      <span className="text-xs text-muted-foreground">
                        {scanModeLabels[run.params.scan_mode] ??
                          run.params.scan_mode}
                      </span>
                      <span className="ml-auto text-xs text-muted-foreground">
                        <LiveDuration run={run} />
                      </span>
                      <span className="w-full text-[11px] text-muted-foreground sm:w-auto">
                        {formatDateTime(run.created_at)}
                      </span>
                    </Link>
                  ))
                )}
              </CardContent>
            </Card>

            <Card>
              <CardHeader className="flex flex-row items-center justify-between">
                <div>
                  <CardTitle className="text-sm">最近命中</CardTitle>
                  <CardDescription>
                    默认脱敏展示，原值查看需审计
                  </CardDescription>
                </div>
                <Button
                  variant="ghost"
                  size="sm"
                  render={<Link href="/findings" />}
                >
                  全部命中
                  <ArrowRight className="size-3.5" />
                </Button>
              </CardHeader>
              <CardContent className="space-y-2">
                {findings.length === 0 ? (
                  <EmptyState
                    title="暂无命中记录"
                    description="扫描完成后命中结果会出现在这里"
                  />
                ) : (
                  findings.map((finding) => (
                    <Link
                      key={finding.id}
                      href={`/findings?q=${encodeURIComponent(finding.repo)}`}
                      className="flex flex-wrap items-center gap-3 rounded-lg border bg-card/60 px-3 py-2.5 transition-colors hover:bg-muted/50"
                    >
                      <StatusBadge
                        value={finding.outcome ?? finding.status}
                        labels={findingOutcomeLabels}
                      />
                      <span className="text-sm font-medium">
                        {providerLabels[finding.provider] ?? finding.provider}
                      </span>
                      <span className="font-mono text-xs text-muted-foreground">
                        {finding.masked_key}
                      </span>
                      <span className="ml-auto max-w-44 truncate text-xs text-muted-foreground">
                        {finding.repo}
                      </span>
                    </Link>
                  ))
                )}
              </CardContent>
            </Card>
          </div>
        </>
      ) : null}
    </div>
  )
}
