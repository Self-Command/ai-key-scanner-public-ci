"use client";

import {
  Activity,
  Archive,
  Building2,
  ExternalLink,
  GitBranch,
  KeyRound,
  Radar,
  RefreshCw,
  Search,
  Wifi,
} from "lucide-react";
import Link from "next/link";
import { useEffect, useState } from "react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import {
  EmptyState,
  ErrorState,
  FilterBar,
  LoadingState,
  MetricCard,
  PageHeader,
} from "@/components/ui-kit";
import { api } from "@/lib/api";
import { useRealtimeRefresh } from "@/components/realtime-provider";
import {
  displayValue,
  formatDateTime,
  labelOf,
  repositorySourceLabels,
  runStatusLabels,
  shortId,
} from "@/lib/labels";
import type { CoverageData } from "@/lib/types";

const coverageModeLabels: Record<string, string> = {
  head_only: "仅当前版本",
  full_history_only: "仅完整历史",
  head: "仅当前版本",
  history: "仅完整历史",
};

const coverageFieldLabels: Record<string, string> = {
  mode: "扫描模式",
  head_coverage: "HEAD 覆盖",
  history_coverage: "历史覆盖",
  history_bounds: "历史边界",
  exhaustive_full_history: "完整历史",
  exhaustive_note: "覆盖说明",
  detector: "检测器",
};

function coverageMode(value: unknown) {
  if (typeof value !== "string") return "—";
  return coverageModeLabels[value] ?? value;
}

function coverageValue(key: string, value: unknown) {
  if (key === "mode") return coverageMode(value);
  if (key === "history_coverage") {
    const text = String(value ?? "");
    if (text.startsWith("disabled")) return "未启用（HEAD-only）";
    if (text.includes("complete Git history")) return "完整 Git 历史（Kingfisher）";
  }
  if (key === "head_coverage") {
    const text = String(value ?? "");
    if (text.includes("not scanned")) return "未扫描（完整历史模式）";
    if (text.includes("shallow checkout")) return "浅克隆 HEAD（受文件/体积上限约束）";
  }
  if (key === "detector") {
    const text = String(value ?? "");
    if (text.includes("builtin rules")) return "内置规则 + Kingfisher HEAD";
    if (text.includes("Kingfisher Git history")) return "Kingfisher Git 历史";
  }
  return displayValue(value);
}

function healthEntries(value: unknown) {
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    return [];
  }
  return Object.entries(value)
    .filter(([, entry]) => ["string", "number", "boolean"].includes(typeof entry))
    .slice(0, 10);
}

export default function CoveragePage() {
  const [data, setData] = useState<CoverageData | null>(null);
  const [runId, setRunId] = useState("");
  const [appliedRunId, setAppliedRunId] = useState("");
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");

  function load(targetRunId = appliedRunId, silent = false) {
    if (!silent) {
      setLoading(true);
      setError("");
    }
    api
      .coverage(targetRunId)
      .then((result) => {
        setData(result);
        setAppliedRunId(targetRunId);
      })
      .catch((exc) => {
        if (!silent) {
          setError(exc instanceof Error ? exc.message : "覆盖数据加载失败");
        }
      })
      .finally(() => {
        if (!silent) setLoading(false);
      });
  }

  useEffect(() => {
    const fromUrl =
      typeof window === "undefined"
        ? ""
        : new URLSearchParams(window.location.search).get("run_id") ?? "";
    setRunId(fromUrl);
    load(fromUrl);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useRealtimeRefresh(
    ["coverage.updated", "run.progress", "run.event", "run.status"],
    () => load(appliedRunId, true),
    400,
  );

  const coverage = data?.coverage ?? {};
  const exhaustive = coverage.exhaustive_full_history;
  const bounds = coverage.history_bounds;
  const sourceHealth = data?.source_health ?? {};
  const totalRepos = data?.repositories_total ?? 0;
  const maxSource = Math.max(1, ...(data?.by_source ?? []).map((item) => item.count));
  const progress = data?.progress ?? {};
  const number = (value: unknown, fallback = 0) => {
    const parsed = Number(value);
    return Number.isFinite(parsed) ? parsed : fallback;
  };
  const completed = number(progress.completed);
  const target = number(progress.max_repos, number(progress.discovered));
  const survivors = number(progress.survivors);
  const discovered = number(progress.discovered);
  const currentRepo = String(progress.current_repo || "");
  const live = ["queued", "running", "stopping"].includes(
    data?.run_status ?? "",
  );
  const percent = target
    ? Math.min(100, Math.round((completed / target) * 100))
    : 0;

  return (
    <div className="space-y-5">
      <PageHeader
        icon={Radar}
        title="覆盖分析"
        description="确认最近或指定任务到底扫了什么、历史是否完整、来源健康度如何。"
        actions={
          <>
            <Button variant="outline" size="sm" onClick={() => load()} disabled={loading}>
              <RefreshCw className={loading ? "size-4 animate-spin" : "size-4"} />
              刷新
            </Button>
            {data?.latest_run_id ? (
              <Button variant="outline" size="sm" render={<Link href={`/runs/${data.latest_run_id}`} />}>
                打开任务
                <ExternalLink className="size-4" />
              </Button>
            ) : null}
          </>
        }
      />

      <FilterBar>
          <div className="space-y-2">
            <div className="text-xs font-medium text-muted-foreground">按任务 ID 查看覆盖</div>
            <Input
              className="w-full min-w-64 font-mono text-xs sm:w-96"
              value={runId}
              onChange={(event) => setRunId(event.target.value)}
              placeholder="留空查看最新任务，或粘贴完整任务 ID"
              onKeyDown={(event) => {
                if (event.key === "Enter") load(runId.trim());
              }}
            />
          </div>
          <Button variant="secondary" onClick={() => load(runId.trim())}>
            <Search className="size-4" />
            查询
          </Button>
          {appliedRunId ? (
            <Button
              variant="ghost"
              onClick={() => {
                setRunId("");
                load("");
              }}
            >
              查看最新
            </Button>
          ) : null}
      </FilterBar>

      {error ? <ErrorState message={error} onRetry={() => load()} /> : null}
      {loading ? <LoadingState label="正在计算覆盖结论…" /> : null}

      {!loading && data ? (
        <>
          <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4">
            <MetricCard
              icon={Activity}
              label="覆盖任务"
              value={data.latest_run_id ? shortId(data.latest_run_id, 10) : "—"}
              hint={
                data.latest_run_id
                  ? `${labelOf(runStatusLabels, data.run_status)} · ${formatDateTime(data.run_created_at)}`
                  : "暂无任务"
              }
            />
            <MetricCard
              icon={GitBranch}
              label="仓库总数"
              value={totalRepos}
              hint="进入仓库注册表的公开仓库"
              tone="text-sky-500"
            />
            <MetricCard
              icon={Archive}
              label="覆盖模式"
              value={coverageMode(coverage.mode)}
              hint="HEAD 与完整历史始终独立"
              tone="text-violet-500"
            />
            <MetricCard
              icon={Building2}
              label="历史完整性"
              value={exhaustive === true ? "完整" : exhaustive === false ? "受限" : "未知"}
              hint={
                exhaustive === true
                  ? "本次覆盖未设置历史边界"
                  : "检查历史边界和参数限制"
              }
              tone={exhaustive === true ? "text-emerald-500" : "text-amber-500"}
            />
          </div>

          <Card className="overflow-hidden">
            <CardContent className="space-y-4 pt-6">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div>
                  <div className="flex items-center gap-2 text-sm font-semibold">
                    <Activity className="size-4 text-primary" />
                    实时扫描覆盖
                    {live ? (
                      <span className="inline-flex items-center gap-1 rounded-full border border-emerald-500/30 bg-emerald-500/10 px-2 py-0.5 text-[11px] font-normal text-emerald-600 dark:text-emerald-400">
                        <Wifi className="size-3" />
                        实时
                      </span>
                    ) : null}
                  </div>
                  <div className="mt-1 text-xs text-muted-foreground">
                    已发现 {discovered} · 已完成 {completed}
                    {target ? ` / ${target}` : ""} · 存活 Key {survivors}
                    {currentRepo ? ` · 正在扫描 ${currentRepo}` : ""}
                  </div>
                </div>
                <div className="text-right">
                  <div className="text-2xl font-semibold tabular-nums">{percent}%</div>
                  <div className="text-[11px] text-muted-foreground">
                    {live ? "随事件流实时更新" : "任务已结束"}
                  </div>
                </div>
              </div>
              <div className="h-2 overflow-hidden rounded-full bg-muted">
                <div
                  className="h-full rounded-full bg-primary transition-[width] duration-500"
                  style={{ width: `${percent}%` }}
                />
              </div>
              <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4">
                <MetricCard
                  icon={Activity}
                  label="已发现仓库"
                  value={discovered}
                  hint={`已开始 ${number(progress.started)} · 失败 ${number(progress.failed)}`}
                />
                <MetricCard
                  icon={GitBranch}
                  label="已完成仓库"
                  value={completed}
                  hint={`目标 ${target || "—"}`}
                  tone="text-sky-500"
                />
                <MetricCard
                  icon={KeyRound}
                  label="存活 Key"
                  value={survivors}
                  hint={`原始候选 ${number(progress.raw_candidates)} · 假 Key ${number(progress.fake_candidates)}`}
                  tone="text-emerald-500"
                />
                <MetricCard
                  icon={Archive}
                  label="验证进度"
                  value={`${number(progress.validation_done)}`}
                  hint={`验证中 ${number(progress.validation_checking)} · 待验证 ${number(progress.validation_pending)}`}
                  tone="text-violet-500"
                />
              </div>
              {data?.run_error ? (
                <div className="rounded-lg border border-destructive/30 bg-destructive/5 px-3 py-2 text-xs text-destructive">
                  任务错误：{data.run_error}
                </div>
              ) : null}
            </CardContent>
          </Card>

          <div className="grid gap-4 xl:grid-cols-2">
            <Card>
              <CardHeader>
                <CardTitle className="text-sm">覆盖声明</CardTitle>
                <CardDescription>来自 report.json 的覆盖结论</CardDescription>
              </CardHeader>
              <CardContent>
                {Object.keys(coverage).length ? (
                  <dl className="grid gap-3 sm:grid-cols-2">
                    {Object.entries(coverage).map(([key, value]) => (
                      <div key={key} className="rounded-lg border bg-muted/20 p-3">
                        <dt className="text-xs text-muted-foreground">
                          {coverageFieldLabels[key] ?? key}
                        </dt>
                        <dd className="mt-1 break-words text-sm">
                          {key === "history_bounds" ? (
                            <pre className="max-h-40 overflow-auto whitespace-pre-wrap text-xs">
                              {displayValue(value)}
                            </pre>
                          ) : (
                            coverageValue(key, value)
                          )}
                        </dd>
                      </div>
                    ))}
                  </dl>
                ) : (
                  <EmptyState
                    title="暂无覆盖结论"
                    description="任务完成并写入 report.json 后会显示覆盖模式和边界。"
                  />
                )}
              </CardContent>
            </Card>

            <Card>
              <CardHeader>
                <CardTitle className="text-sm">来源健康度</CardTitle>
                <CardDescription>发现来源的请求、仓库和错误计数</CardDescription>
              </CardHeader>
              <CardContent>
                {Object.keys(sourceHealth).length ? (
                  <div className="space-y-2">
                    {Object.entries(sourceHealth).map(([name, value]) => (
                      <div
                        key={name}
                        className="flex items-start justify-between gap-3 rounded-lg border p-3"
                      >
                        <Badge variant="outline">
                          {labelOf(repositorySourceLabels, name)}
                        </Badge>
                        <div className="flex max-w-[70%] flex-wrap justify-end gap-1">
                          {healthEntries(value).length ? (
                            healthEntries(value).map(([key, entry]) => (
                              <span
                                key={key}
                                className="rounded-md border bg-background px-1.5 py-0.5 text-[10px] text-muted-foreground"
                              >
                                {key}: {displayValue(entry)}
                              </span>
                            ))
                          ) : (
                            <span className="text-xs text-muted-foreground">
                              {displayValue(value)}
                            </span>
                          )}
                        </div>
                      </div>
                    ))}
                  </div>
                ) : (
                  <EmptyState
                    title="暂无来源健康数据"
                    description="发现阶段没有返回 source_health。"
                  />
                )}
              </CardContent>
            </Card>
          </div>

          <Card>
            <CardHeader>
              <CardTitle className="text-sm">仓库来源分布</CardTitle>
              <CardDescription>当前面板累计发现的仓库来源构成</CardDescription>
            </CardHeader>
            <CardContent>
              {data.by_source.length ? (
                <div className="space-y-3">
                  {data.by_source.map((item) => (
                    <div key={item.name} className="space-y-1.5">
                      <div className="flex items-center justify-between text-sm">
                        <span>{labelOf(repositorySourceLabels, item.name)}</span>
                        <span className="font-medium">{item.count}</span>
                      </div>
                      <div className="h-2 overflow-hidden rounded-full bg-muted">
                        <div
                          className="h-full rounded-full bg-primary"
                          style={{ width: `${(item.count / maxSource) * 100}%` }}
                        />
                      </div>
                    </div>
                  ))}
                </div>
              ) : (
                <EmptyState title="暂无来源分布" description="仓库注册表还没有数据。" />
              )}
            </CardContent>
          </Card>

          {bounds ? (
            <Card>
              <CardHeader>
                <CardTitle className="text-sm">历史边界</CardTitle>
                <CardDescription>本次完整历史扫描实际应用的边界条件</CardDescription>
              </CardHeader>
              <CardContent>
                <pre className="max-h-64 overflow-auto rounded-lg border bg-muted/30 p-4 text-xs">
                  {JSON.stringify(bounds, null, 2)}
                </pre>
              </CardContent>
            </Card>
          ) : null}

          <details className="rounded-xl border bg-card p-4">
            <summary className="cursor-pointer text-sm font-medium">
              技术详情（原始 JSON）
            </summary>
            <pre className="mt-3 max-h-96 overflow-auto rounded-lg bg-muted/30 p-4 text-xs">
              {JSON.stringify(data, null, 2)}
            </pre>
          </details>
        </>
      ) : null}
    </div>
  );
}
