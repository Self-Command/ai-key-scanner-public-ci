"use client";

import type { ColumnDef } from "@tanstack/react-table";
import { ScrollText, ShieldAlert } from "lucide-react";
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
  auditActionLabels,
  formatDateTime,
  labelOf,
  shortId,
  type SelectOption,
} from "@/lib/labels";
import type { AuditEntry } from "@/lib/types";

const PAGE_SIZE = 25;

const actionOptions: SelectOption[] = Object.entries(auditActionLabels).map(
  ([value, label]) => ({ value, label }),
);

export default function AuditPage() {
  const [items, setItems] = useState<AuditEntry[]>([]);
  const [total, setTotal] = useState(0);
  const [page, setPage] = useState(1);
  const [action, setAction] = useState("all");
  const [q, setQ] = useState("");
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const [selected, setSelected] = useState<AuditEntry | null>(null);

  function load(nextPage = 1, silent = false) {
    if (!silent) {
      setLoading(true);
      setError("");
    }
    api
      .audit({
        page: nextPage,
        page_size: PAGE_SIZE,
        action: action === "all" ? "" : action,
        q,
      })
      .then((result) => {
        setItems(result.items);
        setTotal(result.total);
        setPage(result.page);
      })
      .catch((exc) => {
        if (!silent) {
          setError(exc instanceof Error ? exc.message : "审计日志加载失败");
        }
      })
      .finally(() => {
        if (!silent) setLoading(false);
      });
  }

  useEffect(() => {
    load(1);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [action]);

  useRealtimeRefresh(
    ["audit.updated", "run.status", "settings.updated", "finding.updated"],
    () => load(page, true),
    350,
  );

  const columns = useMemo<ColumnDef<AuditEntry>[]>(
    () => [
      {
        accessorKey: "created_at",
        header: "时间",
        cell: ({ row }) => (
          <span className="whitespace-nowrap text-xs">
            {formatDateTime(row.original.created_at)}
          </span>
        ),
      },
      {
        accessorKey: "action",
        header: "操作",
        cell: ({ row }) => (
          <Badge variant="outline">
            {labelOf(auditActionLabels, row.original.action)}
          </Badge>
        ),
      },
      {
        accessorKey: "target",
        header: "目标",
        cell: ({ row }) => (
          <span className="block max-w-52 truncate font-mono text-xs">
            {row.original.target || "—"}
          </span>
        ),
      },
      {
        accessorKey: "ip",
        header: "IP",
        cell: ({ row }) => (
          <span className="font-mono text-xs text-muted-foreground">
            {row.original.ip || "—"}
          </span>
        ),
      },
      {
        accessorKey: "user_agent",
        header: "客户端",
        cell: ({ row }) => (
          <span className="block max-w-64 truncate text-xs text-muted-foreground">
            {row.original.user_agent || "—"}
          </span>
        ),
      },
    ],
    [],
  );

  return (
    <div className="space-y-5">
      <PageHeader
        icon={ScrollText}
        title="审计日志"
        description="登录、任务控制、原始 Key 查看、导出和设置变更全部留痕。"
      />

      <FilterBar
        actions={
          <span className="text-xs text-muted-foreground">
            共 {total} 条审计事件
          </span>
        }
      >
          <FilterSelect
            value={action}
            onChange={setAction}
            allLabel="全部操作"
            options={actionOptions}
            className="w-52"
          />
          <Input
            className="w-full min-w-48 sm:w-72"
            value={q}
            onChange={(event) => setQ(event.target.value)}
            placeholder="搜索目标、IP、客户端…"
            onKeyDown={(event) => {
              if (event.key === "Enter") load(1);
            }}
          />
          <Button variant="secondary" onClick={() => load(1)}>
            搜索
          </Button>
      </FilterBar>

      {error ? <ErrorState message={error} onRetry={() => load(page)} /> : null}
      {loading ? (
        <LoadingState label="正在加载审计日志…" />
      ) : (
        <>
          <DataTable
            data={items}
            columns={columns}
            empty={
              <EmptyState
                title="暂无审计事件"
                description="登录、扫描、导出和原始 Key 查看会生成审计记录。"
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
            <SheetTitle>审计事件详情</SheetTitle>
            <SheetDescription>
              操作上下文、来源地址和 payload。
            </SheetDescription>
          </SheetHeader>
          {selected ? (
            <div className="space-y-5 px-4 pb-8">
              <div className="flex items-center gap-2 rounded-xl border bg-muted/20 p-4">
                <ShieldAlert className="size-5 text-primary" />
                <div>
                  <div className="font-medium">
                    {labelOf(auditActionLabels, selected.action)}
                  </div>
                  <div className="mt-0.5 text-xs text-muted-foreground">
                    {formatDateTime(selected.created_at)}
                  </div>
                </div>
              </div>
              <dl className="grid gap-4 rounded-xl border p-4 sm:grid-cols-2">
                <InfoItem label="动作">{selected.action}</InfoItem>
                <InfoItem label="目标">{selected.target || "—"}</InfoItem>
                <InfoItem label="IP">{selected.ip || "—"}</InfoItem>
                <InfoItem label="会话标识">
                  {selected.id ? shortId(`audit-${selected.id}`, 16) : "—"}
                </InfoItem>
                <div className="sm:col-span-2">
                  <InfoItem label="客户端标识">
                    <span className="break-all text-xs">{selected.user_agent || "—"}</span>
                  </InfoItem>
                </div>
              </dl>
              <div>
                <div className="mb-2 text-sm font-medium">请求上下文</div>
                <pre className="max-h-96 overflow-auto rounded-xl border bg-muted/30 p-4 text-xs">
                  {JSON.stringify(selected.payload ?? {}, null, 2)}
                </pre>
              </div>
              <div className="flex flex-wrap gap-2">
                <CopyButton
                  value={JSON.stringify(selected, null, 2)}
                  label="复制完整事件"
                />
              </div>
            </div>
          ) : null}
        </SheetContent>
      </Sheet>
    </div>
  );
}
