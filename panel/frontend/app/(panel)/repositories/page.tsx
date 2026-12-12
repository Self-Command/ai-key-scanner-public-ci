"use client";

import type { ColumnDef } from "@tanstack/react-table";
import {
  ExternalLink,
  GitBranch,
  GitFork,
  Search,
  Star,
} from "lucide-react";
import Link from "next/link";
import { useEffect, useMemo, useState } from "react";

import { DataTable } from "@/components/data-table";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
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
  PageHeader,
  Pagination,
} from "@/components/ui-kit";
import { api } from "@/lib/api";
import { useRealtimeRefresh } from "@/components/realtime-provider";
import {
  formatDate,
  formatDateTime,
  labelOf,
  repositorySourceLabels,
  shortId,
  type SelectOption,
} from "@/lib/labels";
import type { Repository } from "@/lib/types";

const PAGE_SIZE = 25;

const sourceOptions: SelectOption[] = Object.entries(repositorySourceLabels)
  .filter(([value]) => value !== "unknown")
  .map(([value, label]) => ({ value, label }));

export default function RepositoriesPage() {
  const [items, setItems] = useState<Repository[]>([]);
  const [total, setTotal] = useState(0);
  const [page, setPage] = useState(1);
  const [q, setQ] = useState("");
  const [source, setSource] = useState("all");
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const [selected, setSelected] = useState<Repository | null>(null);

  function load(nextPage = page, silent = false) {
    if (!silent) {
      setLoading(true);
      setError("");
    }
    api
      .repositories({
        page: nextPage,
        page_size: PAGE_SIZE,
        q,
        source: source === "all" ? "" : source,
      })
      .then((result) => {
        setItems(result.items);
        setTotal(result.total);
        setPage(result.page);
      })
      .catch((exc) => {
        if (!silent) {
          setError(exc instanceof Error ? exc.message : "仓库列表加载失败");
        }
      })
      .finally(() => {
        if (!silent) setLoading(false);
      });
  }

  useEffect(() => {
    load(1);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [source]);

  useRealtimeRefresh(
    ["repository.updated", "run.event", "run.status"],
    () => load(page, true),
    400,
  );

  const columns = useMemo<ColumnDef<Repository>[]>(
    () => [
      {
        accessorKey: "full_name",
        header: "仓库",
        cell: ({ row }) => (
          <a
            className="inline-flex items-center gap-1 font-medium text-primary hover:underline"
            href={`https://gitee.com/${row.original.full_name}`}
            target="_blank"
            rel="noreferrer"
            onClick={(event) => event.stopPropagation()}
          >
            {row.original.full_name}
            <ExternalLink className="size-3" />
          </a>
        ),
      },
      {
        accessorKey: "repo_id",
        header: "仓库 ID",
        cell: ({ row }) => (
          <span className="font-mono text-xs text-muted-foreground">
            {row.original.repo_id ?? "—"}
          </span>
        ),
      },
      {
        accessorKey: "created_at",
        header: "创建时间",
        cell: ({ row }) => (
          <span className="whitespace-nowrap text-xs">
            {formatDate(row.original.created_at)}
          </span>
        ),
      },
      {
        accessorKey: "stars",
        header: "Star 数",
        cell: ({ row }) => (
          <span className="inline-flex items-center gap-1 text-xs">
            <Star className="size-3 text-amber-500" />
            {row.original.stars}
          </span>
        ),
      },
      {
        accessorKey: "forks",
        header: "Fork 数",
        cell: ({ row }) => (
          <span className="inline-flex items-center gap-1 text-xs">
            <GitFork className="size-3 text-sky-500" />
            {row.original.forks}
          </span>
        ),
      },
      {
        accessorKey: "fork",
        header: "Fork 状态",
        cell: ({ row }) => (
          <Badge variant={row.original.fork ? "outline" : "secondary"}>
            {row.original.fork ? "是" : "否"}
          </Badge>
        ),
      },
      {
        accessorKey: "source",
        header: "发现来源",
        cell: ({ row }) => (
          <Badge variant="outline">
            {labelOf(repositorySourceLabels, row.original.source)}
          </Badge>
        ),
      },
      {
        accessorKey: "first_seen_at",
        header: "首次发现",
        cell: ({ row }) => (
          <span className="whitespace-nowrap text-xs text-muted-foreground">
            {formatDateTime(row.original.first_seen_at)}
          </span>
        ),
      },
    ],
    [],
  );

  return (
    <div className="space-y-4">
      <PageHeader
        icon={GitBranch}
        title="仓库资产"
        description="查看关键词、用户/组织和可选 ID 窗口发现的公开仓库，以及最近一次来源元数据。"
      />

      <FilterBar
        actions={
          <span className="text-xs text-muted-foreground">
            共 {total} 个仓库
          </span>
        }
      >
          <div className="relative min-w-56 flex-1 sm:max-w-md">
            <Search className="pointer-events-none absolute left-2.5 top-1/2 size-4 -translate-y-1/2 text-muted-foreground" />
            <Input
              className="pl-8"
              value={q}
              onChange={(event) => setQ(event.target.value)}
              placeholder="搜索 owner/repo…"
              onKeyDown={(event) => {
                if (event.key === "Enter") load(1);
              }}
            />
          </div>
          <FilterSelect
            value={source}
            onChange={setSource}
            allLabel="全部来源"
            options={sourceOptions}
            className="w-44"
          />
          <Button variant="secondary" onClick={() => load(1)}>
            搜索
          </Button>
      </FilterBar>

      {error ? <ErrorState message={error} onRetry={() => load(1)} /> : null}
      {loading ? (
        <LoadingState label="正在加载仓库注册表…" />
      ) : (
        <>
          <DataTable
            data={items}
            columns={columns}
            empty={
              <EmptyState
                title="暂无仓库"
                description="启动一次自动发现或手工仓库扫描后，仓库注册表会在这里累积。"
              />
            }
            onRowClick={setSelected}
          />
          <Pagination page={page} pageSize={PAGE_SIZE} total={total} onPageChange={load} />
        </>
      )}

      <Sheet
        open={Boolean(selected)}
        onOpenChange={(open) => !open && setSelected(null)}
      >
        <SheetContent side="right" className="w-full overflow-y-auto sm:max-w-xl">
          <SheetHeader>
            <SheetTitle>仓库详情</SheetTitle>
            <SheetDescription>来源、时间、指标和原始元数据。</SheetDescription>
          </SheetHeader>
          {selected ? (
            <div className="space-y-5 px-4 pb-8">
              <div className="rounded-xl border p-4">
                <div className="flex flex-wrap items-center gap-2">
                  <a
                    className="inline-flex items-center gap-1 text-lg font-semibold text-primary hover:underline"
                    href={`https://gitee.com/${selected.full_name}`}
                    target="_blank"
                    rel="noreferrer"
                  >
                    {selected.full_name}
                    <ExternalLink className="size-4" />
                  </a>
                  {selected.fork ? <Badge variant="outline">Fork 仓库</Badge> : null}
                </div>
                <div className="mt-3 flex flex-wrap gap-3 text-xs text-muted-foreground">
                  <span className="inline-flex items-center gap-1">
                    <Star className="size-3 text-amber-500" />
                    {selected.stars} 星标
                  </span>
                  <span className="inline-flex items-center gap-1">
                    <GitFork className="size-3 text-sky-500" />
                    {selected.forks} 复刻
                  </span>
                  <span>创建：{formatDate(selected.created_at)}</span>
                  <span>首次发现：{formatDateTime(selected.first_seen_at)}</span>
                </div>
              </div>

              <dl className="grid gap-4 rounded-xl border p-4 sm:grid-cols-2">
                <InfoItem label="仓库 ID">{selected.repo_id ?? "—"}</InfoItem>
                <InfoItem label="发现来源">
                  {labelOf(repositorySourceLabels, selected.source)}
                </InfoItem>
                <InfoItem label="最近任务">
                  {selected.last_seen_run_id ? (
                    <Link
                      className="text-primary hover:underline"
                      href={`/runs/${selected.last_seen_run_id}`}
                    >
                      {shortId(selected.last_seen_run_id, 12)}
                    </Link>
                  ) : (
                    "—"
                  )}
                </InfoItem>
                <InfoItem label="仓库链接">
                  <a
                    className="text-primary hover:underline"
                    href={`https://gitee.com/${selected.full_name}`}
                    target="_blank"
                    rel="noreferrer"
                  >
                    打开 Gitee
                  </a>
                </InfoItem>
              </dl>

              <div className="flex flex-wrap gap-2">
                <CopyButton value={selected.full_name} label="复制仓库名" />
                <CopyButton
                  value={`https://gitee.com/${selected.full_name}`}
                  label="复制仓库链接"
                />
                <CopyButton
                  value={JSON.stringify(selected.metadata, null, 2)}
                  label="复制元数据"
                />
              </div>

              <div>
                <div className="mb-2 text-sm font-medium">原始元数据</div>
                <pre className="max-h-96 overflow-auto rounded-xl border bg-muted/30 p-4 text-xs">
                  {JSON.stringify(selected.metadata ?? {}, null, 2)}
                </pre>
              </div>
            </div>
          ) : null}
        </SheetContent>
      </Sheet>
    </div>
  );
}
