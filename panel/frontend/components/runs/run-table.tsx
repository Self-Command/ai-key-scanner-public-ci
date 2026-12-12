"use client"

import Link from "next/link"
import { Eye, RotateCcw, Square, Trash2 } from "lucide-react"

import { Badge } from "@/components/ui/badge"
import { Button } from "@/components/ui/button"
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table"
import { StatusBadge } from "@/components/ui-kit"
import { LiveDuration } from "@/components/runs/live-duration"
import {
  discoveryModeLabels,
  formatDateTime,
  runStatusLabels,
  scanModeLabels,
  shortId,
} from "@/lib/labels"
import type { Run } from "@/lib/types"

const activeStatuses = new Set(["queued", "running", "stopping"])

export function RunTable({
  runs,
  busyId,
  onStop,
  onRetry,
  onDelete,
}: {
  runs: Run[]
  busyId?: string
  onStop: (run: Run) => void
  onRetry: (run: Run) => void
  onDelete: (run: Run) => void
}) {
  return (
    <div className="overflow-x-auto rounded-xl border bg-card">
      <Table className="min-w-[980px]">
        <TableHeader>
          <TableRow>
            <TableHead>任务</TableHead>
            <TableHead>状态</TableHead>
            <TableHead>模式</TableHead>
            <TableHead>仓库 / 存活</TableHead>
            <TableHead>创建时间</TableHead>
            <TableHead>耗时</TableHead>
            <TableHead className="text-right">操作</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {runs.length === 0 ? (
            <TableRow>
              <TableCell
                colSpan={7}
                className="py-12 text-center text-muted-foreground"
              >
                暂无扫描任务
              </TableCell>
            </TableRow>
          ) : (
            runs.map((run) => {
              const active = activeStatuses.has(run.status)
              const summary = run.summary.summary ?? {}
              const progress = run.progress ?? {}
              const repos = Number(
                active
                  ? (progress.completed ?? summary.repos_scanned ?? 0)
                  : (summary.repos_scanned ?? progress.completed ?? 0)
              )
              const target = Number(
                progress.max_repos ?? progress.discovered ?? 0
              )
              const survivors = Number(
                progress.survivors ?? summary.survivors ?? 0
              )
              return (
                <TableRow
                  key={run.id}
                  className="transition-colors hover:bg-muted/40"
                >
                  <TableCell>
                    <Link
                      href={`/runs/${run.id}`}
                      className="font-mono text-xs font-medium underline-offset-4 hover:underline"
                    >
                      {shortId(run.id, 12)}
                    </Link>
                    {run.exit_code !== null ? (
                      <div className="mt-1 text-[11px] text-muted-foreground">
                        exit {run.exit_code}
                      </div>
                    ) : null}
                  </TableCell>
                  <TableCell>
                    <StatusBadge value={run.status} labels={runStatusLabels} />
                  </TableCell>
                  <TableCell>
                    <div className="flex flex-wrap gap-1">
                      <Badge variant="outline">
                        {scanModeLabels[run.params.scan_mode] ??
                          run.params.scan_mode}
                      </Badge>
                      <Badge variant="secondary">
                        {discoveryModeLabels[run.params.discovery_mode] ??
                          run.params.discovery_mode ??
                          "自动发现"}
                      </Badge>
                    </div>
                  </TableCell>
                  <TableCell>
                    <div className="text-sm">
                      {repos}
                      {target ? ` / ${target}` : ""} 个仓库
                    </div>
                    <div className="text-xs text-muted-foreground">
                      存活 {survivors}
                      {active
                        ? ` · 验证中 ${Number(progress.validation_checking ?? 0) + Number(progress.validation_pending ?? 0)}`
                        : ""}
                    </div>
                  </TableCell>
                  <TableCell className="text-xs text-muted-foreground">
                    {formatDateTime(run.created_at)}
                  </TableCell>
                  <TableCell className="text-xs text-muted-foreground">
                    <LiveDuration run={run} />
                  </TableCell>
                  <TableCell>
                    <div className="flex justify-end gap-1">
                      {active ? (
                        <Button
                          variant="ghost"
                          size="icon-sm"
                          title="停止任务"
                          aria-label="停止任务"
                          disabled={busyId === run.id}
                          onClick={() => onStop(run)}
                        >
                          <Square className="size-3.5" />
                        </Button>
                      ) : (
                        <Button
                          variant="ghost"
                          size="icon-sm"
                          title="重试任务"
                          aria-label="重试任务"
                          disabled={busyId === run.id}
                          onClick={() => onRetry(run)}
                        >
                          <RotateCcw className="size-3.5" />
                        </Button>
                      )}
                      <Button
                        variant="ghost"
                        size="icon-sm"
                        title="查看详情"
                        aria-label="查看详情"
                        render={<Link href={`/runs/${run.id}`} />}
                      >
                        <Eye className="size-3.5" />
                      </Button>
                      <Button
                        variant="ghost"
                        size="icon-sm"
                        title="删除任务"
                        aria-label="删除任务"
                        disabled={active || busyId === run.id}
                        onClick={() => onDelete(run)}
                      >
                        <Trash2 className="size-3.5" />
                      </Button>
                    </div>
                  </TableCell>
                </TableRow>
              )
            })
          )}
        </TableBody>
      </Table>
    </div>
  )
}
