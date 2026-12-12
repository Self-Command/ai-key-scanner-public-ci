"use client";

import type { ColumnDef } from "@tanstack/react-table";
import { ExternalLink, Gauge, RefreshCw, ShieldCheck, Timer } from "lucide-react";
import Link from "next/link";
import { useEffect, useMemo, useState } from "react";

import { DataTable } from "@/components/data-table";
import { ValidationAttempts } from "@/components/validation-attempts";
import { Button } from "@/components/ui/button";
import { Card, CardContent } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import {
  Sheet,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from "@/components/ui/sheet";
import {
  CopyButton,
  EmptyState,
  ErrorState,
  FilterBar,
  FilterSelect,
  InfoItem,
  LoadingState,
  MetricCard,
  PageHeader,
  Pagination,
  StatusBadge,
} from "@/components/ui-kit";
import { api } from "@/lib/api";
import { useRealtimeRefresh } from "@/components/realtime-provider";
import {
  displayJsonValue,
  findingOutcomeLabels,
  findingOutcomeOptions,
  formatDateTime,
  labelOf,
  providerLabels,
  providerOptions,
  quotaKindLabels,
  quotaStatusLabels,
  shortId,
  validationMethodLabels,
} from "@/lib/labels";
import type { ProviderDefault, Validation } from "@/lib/types";

const PAGE_SIZE = 25;

export default function ValidationsPage() {
  const [items, setItems] = useState<Validation[]>([]);
  const [total, setTotal] = useState(0);
  const [page, setPage] = useState(1);
  const [provider, setProvider] = useState("all");
  const [status, setStatus] = useState("all");
  const [method, setMethod] = useState("all");
  const [quotaStatus, setQuotaStatus] = useState("all");
  const [sortMode, setSortMode] = useState("priority");
  const [dedupeMode, setDedupeMode] = useState("key");
  const [q, setQ] = useState("");
  const [runId, setRunId] = useState("");
  const [appliedRunId, setAppliedRunId] = useState("");
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const [selected, setSelected] = useState<Validation | null>(null);
  const [providers, setProviders] = useState<Record<string, ProviderDefault>>(
    {},
  );
  const dynamicProviderOptions = Object.keys(providers).length
    ? Object.entries(providers)
        .map(([value, item]) => ({
          value,
          label: item.name || providerLabels[value] || value,
        }))
        .sort((a, b) => a.label.localeCompare(b.label, "zh-CN"))
    : providerOptions;

  function load(
    nextPage = 1,
    targetRunId = appliedRunId,
    silent = false,
  ) {
    if (!silent) {
      setLoading(true);
      setError("");
    }
    api
      .validations({
        page: nextPage,
        page_size: PAGE_SIZE,
        run_id: targetRunId,
        provider: provider === "all" ? "" : provider,
        display_status: status === "all" ? "" : status,
        method: method === "all" ? "" : method,
        quota_status: quotaStatus === "all" ? "" : quotaStatus,
        sort: sortMode,
        dedupe: dedupeMode,
        q,
      })
      .then((result) => {
        setItems(result.items);
        setTotal(result.total);
        setPage(result.page);
        setAppliedRunId(targetRunId);
      })
      .catch((exc) => {
        if (!silent) {
          setError(exc instanceof Error ? exc.message : "验证数据加载失败");
        }
      })
      .finally(() => {
        if (!silent) setLoading(false);
      });
  }

  useEffect(() => {
    load(1);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [provider, status, method, quotaStatus, sortMode, dedupeMode]);

  useEffect(() => {
    api
      .providers()
      .then((result) => setProviders(result.providers))
      .catch(() => undefined);
  }, []);

  useRealtimeRefresh(
    ["validation.updated", "finding.updated", "run.status"],
    () => load(page, appliedRunId, true),
    400,
  );

  const methodOptions = Object.entries(validationMethodLabels).map(
    ([value, label]) => ({ value, label }),
  );
  const quotaOptions = Object.entries(quotaStatusLabels).map(([value, label]) => ({
    value,
    label,
  }));

  const validCount = items.filter((item) =>
    ["valid", "valid_no_quota"].includes(item.display_status || ""),
  ).length;
  const quotaCount = items.filter(
    (item) => item.quota_status === "QUOTA_OK" || item.quota_status === "QUOTA_HAS",
  ).length;
  const averageLatency = items.length
    ? Math.round(
        items.reduce((sum, item) => sum + (item.latency_ms ?? 0), 0) /
          items.length,
      )
    : 0;

  const columns = useMemo<ColumnDef<Validation>[]>(
    () => [
      {
        accessorKey: "provider",
        header: "厂商",
        cell: ({ row }) => (
          <span className="font-medium">
            {providers[row.original.provider]?.name ||
              labelOf(providerLabels, row.original.provider)}
          </span>
        ),
      },
      {
        accessorKey: "fingerprint",
        header: "Key 指纹",
        cell: ({ row }) => (
          <span className="flex max-w-40 items-center gap-1.5">
            <span className="truncate font-mono text-xs">
              {shortId(row.original.fingerprint || "", 16) || "—"}
            </span>
            {(row.original.occurrence_count ?? 1) > 1 ? (
              <span className="shrink-0 text-[10px] text-muted-foreground">
                ×{row.original.occurrence_count}
              </span>
            ) : null}
          </span>
        ),
      },
      {
        accessorKey: "display_status",
        header: "结果",
        cell: ({ row }) => (
          <StatusBadge
            value={row.original.display_status || row.original.status}
            labels={findingOutcomeLabels}
          />
        ),
      },
      {
        accessorKey: "method",
        header: "验证方式",
        cell: ({ row }) => (
          <span className="text-xs">
            {labelOf(validationMethodLabels, row.original.method)}
          </span>
        ),
      },
      {
        accessorKey: "http_status",
        header: "HTTP",
        cell: ({ row }) => (
          <span className="font-mono text-xs">{row.original.http_status || "—"}</span>
        ),
      },
      {
        accessorKey: "quota_status",
        header: "额度",
        cell: ({ row }) => (
          <span className="block max-w-44 truncate text-xs">
            {row.original.quota_display ||
              row.original.quota_summary ||
              labelOf(quotaStatusLabels, row.original.quota_status)}
          </span>
        ),
      },
      {
        accessorKey: "latency_ms",
        header: "延迟",
        cell: ({ row }) => (
          <span className="whitespace-nowrap text-xs">
            {row.original.latency_ms ? `${row.original.latency_ms} ms` : "—"}
          </span>
        ),
      },
      {
        accessorKey: "checked_at",
        header: "检查时间",
        cell: ({ row }) => (
          <span className="whitespace-nowrap text-xs text-muted-foreground">
            {formatDateTime(row.original.checked_at)}
          </span>
        ),
      },
    ],
    [],
  );

  return (
    <div className="space-y-5">
      <PageHeader
        icon={ShieldCheck}
        title="Key 验证"
        description="展示额度查询、有效性和最小只读请求结果；无额度接口的厂商也会给出有效性结论。"
        actions={
          <Button variant="outline" size="sm" onClick={() => load(page)} disabled={loading}>
            <RefreshCw className={loading ? "size-4 animate-spin" : "size-4"} />
            刷新
          </Button>
        }
      />

      <div className="grid gap-3 sm:grid-cols-3">
        <MetricCard
          icon={ShieldCheck}
          label="当前页有效"
          value={validCount}
          hint={`本页 ${items.length} 条验证记录`}
          tone="text-emerald-500"
        />
        <MetricCard
          icon={Gauge}
          label="额度查询成功"
          value={quotaCount}
          hint="有额度接口且查询成功"
          tone="text-sky-500"
        />
        <MetricCard
          icon={Timer}
          label="平均延迟"
          value={`${averageLatency} ms`}
          hint="当前页接口响应"
          tone="text-amber-500"
        />
      </div>

      <FilterBar
        actions={
          <span className="text-xs text-muted-foreground">
            共 {total} 条验证记录
          </span>
        }
      >
          <div className="space-y-2">
            <div className="text-xs font-medium text-muted-foreground">按任务查看验证</div>
            <Input
              className="w-full min-w-56 font-mono text-xs sm:w-80"
              value={runId}
              onChange={(event) => setRunId(event.target.value)}
              placeholder="留空查看全部任务"
              onKeyDown={(event) => {
                if (event.key === "Enter") load(1, runId.trim());
              }}
            />
          </div>
          <FilterSelect
            value={provider}
            onChange={setProvider}
            allLabel="全部厂商"
            options={dynamicProviderOptions}
            className="w-44"
          />
          <FilterSelect
            value={status}
            onChange={setStatus}
            allLabel="全部验证状态"
            options={findingOutcomeOptions}
            className="w-44"
          />
          <FilterSelect
            value={method}
            onChange={setMethod}
            allLabel="全部验证方式"
            options={methodOptions}
            className="w-40"
          />
          <FilterSelect
            value={quotaStatus}
            onChange={setQuotaStatus}
            allLabel="全部额度状态"
            options={quotaOptions}
            className="w-44"
          />
          <Select
            value={sortMode}
            onValueChange={(value) => value && setSortMode(value)}
            items={[
              { value: "priority", label: "有效优先 · 额度最高" },
              { value: "quota", label: "额度从高到低" },
              { value: "newest", label: "最新验证" },
            ]}
          >
            <SelectTrigger className="w-48" data-testid="validation-sort">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value="priority">有效优先 · 额度最高</SelectItem>
              <SelectItem value="quota">额度从高到低</SelectItem>
              <SelectItem value="newest">最新验证</SelectItem>
            </SelectContent>
          </Select>
          <Select
            value={dedupeMode}
            onValueChange={(value) => value && setDedupeMode(value)}
            items={[
              { value: "key", label: "按 Key 去重" },
              { value: "occurrence", label: "全部验证记录" },
            ]}
          >
            <SelectTrigger className="w-40" data-testid="validation-dedupe">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value="key">按 Key 去重</SelectItem>
              <SelectItem value="occurrence">全部验证记录</SelectItem>
            </SelectContent>
          </Select>
          <Input
            className="w-full min-w-48 sm:w-64"
            value={q}
            onChange={(event) => setQ(event.target.value)}
            placeholder="搜索厂商、端点、错误…"
            onKeyDown={(event) => {
              if (event.key === "Enter") load(1);
            }}
          />
          <Button variant="secondary" onClick={() => load(1)}>
            搜索
          </Button>
          {appliedRunId ? (
            <Button
              variant="ghost"
              onClick={() => {
                setRunId("");
                load(1, "");
              }}
            >
              查看全部任务
            </Button>
          ) : null}
      </FilterBar>

      {error ? (
        <ErrorState message={error} onRetry={() => load(page, appliedRunId)} />
      ) : null}
      {loading ? (
        <LoadingState label="正在加载验证结果…" />
      ) : (
        <>
          <DataTable
            data={items}
            columns={columns}
            empty={
              <EmptyState
                title="暂无验证记录"
                description="独立验证层会自动验证存活 Key，有效性和额度结果会实时显示在这里。"
              />
            }
            onRowClick={setSelected}
          />
          <Pagination
            page={page}
            pageSize={PAGE_SIZE}
            total={total}
            onPageChange={load}
          />
        </>
      )}

      <Sheet
        open={Boolean(selected)}
        onOpenChange={(open) => !open && setSelected(null)}
      >
        <SheetContent side="right" className="w-full overflow-y-auto sm:max-w-xl">
          <SheetHeader>
            <SheetTitle>验证详情</SheetTitle>
            <SheetDescription>
              有效性、额度接口、最小请求和错误详情。
            </SheetDescription>
          </SheetHeader>
          {selected ? (
            <div className="space-y-5 px-4 pb-8">
              <div className="flex flex-wrap gap-2">
                <StatusBadge
                  value={selected.display_status || selected.status}
                  labels={findingOutcomeLabels}
                />
              </div>
              <div className="rounded-lg border bg-muted/20 px-3 py-2 text-sm">
                额度：{selected.quota_display || selected.quota_summary || "—"}
                {selected.quota_kind ? (
                  <span className="ml-1 text-xs text-muted-foreground">
                    · {labelOf(quotaKindLabels, selected.quota_kind)}
                  </span>
                ) : null}
              </div>

              <dl className="grid gap-4 rounded-xl border p-4 sm:grid-cols-2">
                <InfoItem label="厂商">
                  {providers[selected.provider]?.name ||
                    labelOf(providerLabels, selected.provider)}
                </InfoItem>
                <InfoItem label="验证方式">
                  {labelOf(validationMethodLabels, selected.method)}
                </InfoItem>
                <InfoItem label="内部验证状态">{selected.status}</InfoItem>
                <InfoItem label="HTTP 状态">{selected.http_status || "—"}</InfoItem>
                <InfoItem label="延迟">
                  {selected.latency_ms ? `${selected.latency_ms} ms` : "—"}
                </InfoItem>
                <InfoItem label="检查时间">
                  {formatDateTime(selected.checked_at)}
                </InfoItem>
                <InfoItem label="任务">
                  <Link
                    className="inline-flex items-center gap-1 text-primary hover:underline"
                    href={`/runs/${selected.run_id}`}
                  >
                    {shortId(selected.run_id, 12)}
                    <ExternalLink className="size-3" />
                  </Link>
                </InfoItem>
                <InfoItem label="命中记录 ID">
                  {selected.finding_id ? (
                    <Link
                      className="text-primary hover:underline"
                      href={`/findings?finding_id=${selected.finding_id}`}
                    >
                      #{selected.finding_id}
                    </Link>
                  ) : (
                    "—"
                  )}
                </InfoItem>
                <InfoItem label="端点">
                  <span className="break-all font-mono text-xs">
                    {selected.endpoint || "—"}
                  </span>
                </InfoItem>
              </dl>

              <div className="rounded-xl border p-4">
                <div className="mb-3 text-sm font-semibold">额度信息</div>
                <dl className="grid gap-4 sm:grid-cols-2">
                  <InfoItem label="上限">
                    {displayJsonValue(selected.quota_limit)}
                  </InfoItem>
                  <InfoItem label="已用">
                    {displayJsonValue(selected.quota_used)}
                  </InfoItem>
                  <InfoItem label="剩余">
                    {displayJsonValue(selected.quota_remaining)}
                  </InfoItem>
                  <details className="sm:col-span-2 rounded-lg border bg-muted/20 p-3">
                    <summary className="cursor-pointer text-xs font-medium text-muted-foreground">
                      额度技术详情
                    </summary>
                    <InfoItem label="原始额度状态">
                      {labelOf(quotaStatusLabels, selected.quota_status)}
                    </InfoItem>
                  </details>
                  {selected.quota_raw ? (
                    <div className="sm:col-span-2">
                      <div className="text-xs text-muted-foreground">额度原始响应</div>
                      <pre className="mt-1 max-h-64 overflow-auto rounded-lg bg-muted/30 p-3 text-xs">
                        {displayJsonValue(selected.quota_raw)}
                      </pre>
                    </div>
                  ) : null}
                </dl>
              </div>

              {selected.error ? (
                <div className="rounded-xl border border-destructive/30 bg-destructive/5 p-4">
                  <div className="text-sm font-semibold text-destructive">验证错误</div>
                  <pre className="mt-2 whitespace-pre-wrap text-xs text-muted-foreground">
                    {selected.error}
                  </pre>
                </div>
              ) : null}

              <ValidationAttempts
                attempts={selected.attempts}
                defaultOpen
              />

              <div className="flex flex-wrap gap-2">
                <CopyButton value={selected.endpoint} label="复制端点" />
                <CopyButton
                  value={JSON.stringify(selected, null, 2)}
                  label="复制完整记录"
                />
              </div>

              {selected.quota_status === "QUOTA_NOT_CHECKED" ? (
                <div className="rounded-xl border border-sky-500/30 bg-sky-500/5 p-4 text-sm text-muted-foreground">
                  本次仅通过模型接口验证 Key，额度没有被查询；这不代表厂商没有额度接口。
                </div>
              ) : selected.quota_status === "NO_QUOTA_ENDPOINT" ? (
                <div className="rounded-xl border border-sky-500/30 bg-sky-500/5 p-4 text-sm text-muted-foreground">
                  该厂商没有稳定的额度查询接口，系统已使用 models 或最小只读请求验证 Key 是否有效。
                </div>
              ) : null}
            </div>
          ) : null}
        </SheetContent>
      </Sheet>
    </div>
  );
}
