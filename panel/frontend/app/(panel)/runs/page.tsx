"use client";

import {
  Activity,
  CalendarClock,
  Plus,
  RefreshCw,
  Search,
} from "lucide-react";
import { useRouter } from "next/navigation";
import { useEffect, useMemo, useState } from "react";
import { toast } from "sonner";

import { RunForm } from "@/components/runs/run-form";
import { RunTable } from "@/components/runs/run-table";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
  SheetTrigger,
} from "@/components/ui/sheet";
import {
  ConfirmDialog,
  EmptyState,
  ErrorState,
  FilterBar,
  FilterSelect,
  LoadingState,
  PageHeader,
  Pagination,
} from "@/components/ui-kit";
import { api } from "@/lib/api";
import {
  discoveryModeLabels,
  runStatusOptions,
  scanModeOptions,
} from "@/lib/labels";
import type { Run } from "@/lib/types";
import { useRealtimeRefresh } from "@/components/realtime-provider";

const PAGE_SIZE = 20;
const activeStatuses = new Set(["queued", "running", "stopping"]);
// `range-id` / `manual` are retired discovery channels; keep `auto` only as a
// historical filter value so 0.3.0 runs can still be found.
const discoveryModeFilters = ["auto", "keyword"].map((value) => ({
  value,
  label: discoveryModeLabels[value],
}));

export default function RunsPage() {
  const router = useRouter();
  const [runs, setRuns] = useState<Run[]>([]);
  const [page, setPage] = useState(1);
  const [total, setTotal] = useState(0);
  const [status, setStatus] = useState("all");
  const [scanMode, setScanMode] = useState("all");
  const [discoveryMode, setDiscoveryMode] = useState("all");
  const [query, setQuery] = useState("");
  const [open, setOpen] = useState(false);
  const [scheduleOpen, setScheduleOpen] = useState(false);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const [busyId, setBusyId] = useState("");
  const [deleteTarget, setDeleteTarget] = useState<Run | null>(null);

  const hasActiveRuns = useMemo(
    () => runs.some((run) => activeStatuses.has(run.status)),
    [runs],
  );

  function load(nextPage = page, options?: { silent?: boolean }) {
    if (!options?.silent) {
      setLoading(true);
      setError("");
    }
    api
      .runs({
        page: nextPage,
        page_size: PAGE_SIZE,
        status: status === "all" ? "" : status,
        scan_mode: scanMode === "all" ? "" : scanMode,
        discovery_mode: discoveryMode === "all" ? "" : discoveryMode,
        q: query.trim(),
      })
      .then((result) => {
        setRuns(result.items);
        setTotal(result.total);
        setPage(result.page);
      })
      .catch((exc) => {
        if (!options?.silent) {
          setError(exc instanceof Error ? exc.message : "任务列表加载失败");
        }
      })
      .finally(() => {
        if (!options?.silent) setLoading(false);
      });
  }

  useEffect(() => {
    load(1);
  }, [status, scanMode, discoveryMode]);

  useEffect(() => {
    if (!hasActiveRuns) return;
    const timer = window.setInterval(() => load(page, { silent: true }), 15_000);
    return () => window.clearInterval(timer);
  }, [hasActiveRuns, page, status, scanMode, discoveryMode, query]);

  useRealtimeRefresh(
    ["run.status", "run.event", "run.progress", "run.deleted"],
    () => load(page, { silent: true }),
    300,
  );

  async function stop(run: Run) {
    setBusyId(run.id);
    try {
      await api.stopRun(run.id);
      toast.success("已发送停止指令");
      load(page, { silent: true });
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "停止任务失败");
    } finally {
      setBusyId("");
    }
  }

  async function retry(run: Run) {
    setBusyId(run.id);
    try {
      const next = await api.retryRun(run.id);
      toast.success("已创建重试任务");
      router.push(`/runs/${next.id}`);
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "重试任务失败");
    } finally {
      setBusyId("");
    }
  }

  async function deleteRun() {
    if (!deleteTarget) return;
    try {
      await api.deleteRun(deleteTarget.id);
      toast.success("任务已删除");
      setDeleteTarget(null);
      load(page);
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "删除任务失败");
    }
  }

  return (
    <div className="space-y-5">
      <PageHeader
        icon={Activity}
        title="扫描任务"
        description="创建、筛选、停止、重试和审计每一次 HEAD 或完整历史扫描。"
        actions={
          <>
            <Button
              variant="outline"
              size="sm"
              onClick={() => load(page)}
              disabled={loading}
            >
              <RefreshCw className={loading ? "size-4 animate-spin" : "size-4"} />
              刷新
            </Button>
            <Button
              variant="outline"
              size="sm"
              onClick={() => setScheduleOpen(true)}
              data-testid="scheduled-scan-trigger"
            >
              <CalendarClock className="size-4" />
              定时扫描
            </Button>
            <Sheet open={open} onOpenChange={setOpen}>
              <SheetTrigger
                render={<Button size="sm" data-testid="new-scan-trigger" />}
              >
                <Plus className="size-4" />
                新建扫描
              </SheetTrigger>
              <SheetContent
                side="right"
                className="overflow-y-auto"
                style={{ width: "min(100vw, 1040px)", maxWidth: "1040px" }}
              >
                <SheetHeader>
                  <SheetTitle>新建扫描任务</SheetTitle>
                  <SheetDescription>
                    先选扫描方式和时间范围；专家参数按需展开，提交前右侧会显示摘要。
                  </SheetDescription>
                </SheetHeader>
                <div className="px-4 pb-8">
                  <RunForm
                    onCreated={(run) => {
                      setOpen(false);
                      router.push(`/runs/${run.id}`);
                    }}
                  />
                </div>
              </SheetContent>
            </Sheet>
            <Sheet open={scheduleOpen} onOpenChange={setScheduleOpen}>
              <SheetContent
                side="right"
                className="overflow-y-auto"
                style={{ width: "min(100vw, 1040px)", maxWidth: "1040px" }}
              >
                <SheetHeader>
                  <SheetTitle>定时扫描</SheetTitle>
                  <SheetDescription>
                    和手动扫描使用同一套参数；保存后由后台按频率自动启动。
                  </SheetDescription>
                </SheetHeader>
                <div className="px-4 pb-8">
                  <RunForm
                    mode="schedule"
                    onScheduled={() => {
                      setScheduleOpen(false);
                      load(page, { silent: true });
                    }}
                  />
                </div>
              </SheetContent>
            </Sheet>
          </>
        }
      />

      <FilterBar
        actions={
          <span className="text-xs text-muted-foreground">
            共 {total} 个任务
            {hasActiveRuns ? " · 自动刷新中" : ""}
          </span>
        }
      >
        <div className="relative min-w-56 flex-1 sm:max-w-sm">
          <Search className="absolute left-2.5 top-2 size-4 text-muted-foreground" />
          <Input
            className="pl-8"
            placeholder="按任务 ID 搜索…"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter") load(1);
            }}
          />
        </div>
        <FilterSelect
          value={status}
          onChange={setStatus}
          allLabel="全部状态"
          options={runStatusOptions}
        />
        <FilterSelect
          value={scanMode}
          onChange={setScanMode}
          allLabel="全部模式"
          options={scanModeOptions}
        />
        <FilterSelect
          value={discoveryMode}
          onChange={setDiscoveryMode}
          allLabel="全部发现来源"
          options={discoveryModeFilters}
        />
        <Button variant="secondary" size="sm" onClick={() => load(1)}>
          搜索
        </Button>
      </FilterBar>

      {error ? <ErrorState message={error} onRetry={() => load(page)} /> : null}
      {loading && runs.length === 0 ? (
        <LoadingState label="正在加载扫描任务…" />
      ) : runs.length === 0 && !error ? (
        <EmptyState
          icon={Activity}
          title="还没有扫描任务"
          description="点击“新建扫描”开始第一次 HEAD 或完整历史扫描。"
          action={
            <Button size="sm" onClick={() => setOpen(true)}>
              <Plus className="size-4" />
              新建扫描
            </Button>
          }
        />
      ) : (
        <>
          <RunTable
            runs={runs}
            busyId={busyId}
            onStop={stop}
            onRetry={retry}
            onDelete={setDeleteTarget}
          />
          <Pagination
            page={page}
            pageSize={PAGE_SIZE}
            total={total}
            onPageChange={load}
          />
        </>
      )}

      <ConfirmDialog
        open={Boolean(deleteTarget)}
        onOpenChange={(next) => !next && setDeleteTarget(null)}
        title="删除扫描任务"
        description="只删除任务记录与任务目录；命中 Key、验证额度、关键词统计和来源信息会保留，仍可在命中结果中追溯。"
        confirmLabel="确认删除"
        danger
        onConfirm={deleteRun}
      />
    </div>
  );
}
