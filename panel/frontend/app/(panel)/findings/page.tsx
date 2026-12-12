"use client";

import type { ColumnDef } from "@tanstack/react-table";
import {
  Copy,
  Download,
  ExternalLink,
  Eye,
  EyeOff,
  FileCode2,
  Fingerprint,
  KeyRound,
  Link2,
  Loader2,
  Play,
  Search,
  ShieldCheck,
  ShieldQuestion,
} from "lucide-react";
import Link from "next/link";
import { useEffect, useMemo, useState } from "react";
import { toast } from "sonner";

import { DataTable } from "@/components/data-table";
import { ValidationAttempts } from "@/components/validation-attempts";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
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
  ConfirmDialog,
  CopyButton,
  EmptyState,
  ErrorState,
  FilterBar,
  FilterSelect,
  InfoItem,
  LoadingState,
  PageHeader,
  Pagination,
  StatusBadge,
} from "@/components/ui-kit";
import { api } from "@/lib/api";
import { useRealtimeRefresh } from "@/components/realtime-provider";
import {
  defaultManualEndpoint,
  manualEndpointError,
  parseManualRoutes,
} from "@/lib/manual-validation";
import {
  displayJsonValue,
  findingOutcomeLabels,
  findingOutcomeOptions,
  findingStateLabels,
  findingStateOptions,
  formatDateTime,
  labelOf,
  providerLabels,
  providerOptions,
  quotaKindLabels,
  quotaStatusLabels,
  repositorySourceLabels,
  runStatusLabels,
  scopeLabels,
  scopeOptions,
  shortId,
  validationMethodLabels,
  validationStatusLabels,
} from "@/lib/labels";
import type {
  Finding,
  FindingValidation,
  ManualValidationResult,
  ProviderDefault,
  Validation,
} from "@/lib/types";

const PAGE_SIZE = 25;

const reasonLabels: Record<string, string> = {
  placeholder_word: "占位词",
  template_reference: "模板引用",
  example_file: "示例文件",
  test_path: "测试路径",
  docs_path: "文档路径",
  suspicious_path: "可疑样例路径",
  generated_doc_path: "生成文档路径",
  test_fixture_path: "测试夹具路径",
  example_file_path: "示例文件路径",
  custom_path: "自定义路径规则",
  test_or_demo_marker: "测试或演示标记",
  repeated_characters: "重复字符",
  x_placeholder: "X 占位符",
  low_entropy: "低熵",
  low_character_diversity: "字符多样性不足",
  low_diversity: "字符多样性不足",
  too_short: "长度过短",
  invalid_format: "格式不合法",
  below_min_confidence: "低于最小置信度",
};

function displayReason(reason: string) {
  if (reason.startsWith("placeholder_word:")) {
    return `占位词：${reason.split(":", 2)[1]}`;
  }
  return reasonLabels[reason] ?? reason;
}

function compactValue(value: string | null | undefined, length = 42) {
  const text = displayJsonValue(value).replace(/\s+/g, " ").trim();
  return text.length > length ? `${text.slice(0, length)}…` : text;
}

const FAKE_FINDING_STATUSES = new Set([
  "PLACEHOLDER",
  "INVALID_FORMAT",
  "LIKELY_FAKE",
  "LOW_CONFIDENCE",
  "CANARY",
]);

type ManualPhase = "idle" | "submitting" | "waiting" | "completed" | "failed";

type BulkFeedback = {
  action: "set_state" | "revalidate";
  mode?: string;
  updated: number;
  skipped: number;
  items: {
    finding_id: number;
    status?: string;
    method?: string;
    quota_status?: string;
  }[];
  details: Record<number, Validation>;
};

function findingOutcome(finding: Finding) {
  if (finding.display_status) return finding.display_status;
  if (finding.outcome) return finding.outcome;
  if (FAKE_FINDING_STATUSES.has(finding.status)) return "fake";
  const validationStatus = String(
    finding.validation?.status || finding.validation_status || "",
  ).toUpperCase();
  if (validationStatus === "VALID") return "valid";
  if (["INVALID", "FORBIDDEN", "RATE_LIMITED"].includes(validationStatus)) {
    return "invalid";
  }
  if (
    ["NO_ENDPOINT", "NO_SECRET", "UNKNOWN_PROVIDER", "NO_KEY", "UNKNOWN"].includes(
      validationStatus,
    )
  ) {
    return "unverifiable";
  }
  if (["queued", "running", "stopping"].includes(finding.run_status ?? "")) {
    return "checking";
  }
  return "pending";
}

function quotaSummary(finding: Finding) {
  const validation = finding.validation;
  const directSummary = validation?.quota_summary || finding.quota_summary;
  if (directSummary) return directSummary;
  if (
    !validation &&
    ["queued", "running", "stopping"].includes(finding.run_status ?? "")
  ) {
    return "验证层处理中";
  }
  const quotaStatus =
    validation?.quota_status || finding.quota_status || "";
  if (quotaStatus === "QUOTA_HAS" || quotaStatus === "QUOTA_OK") {
    const remaining = validation?.quota_remaining || finding.quota_remaining;
    const limit = validation?.quota_limit || finding.quota_limit;
    if (remaining) return `剩余：${compactValue(remaining)}`;
    if (limit) return `额度：${compactValue(limit)}`;
    return "额度已获取";
  }
  if (quotaStatus === "QUOTA_QUERY_FAILED" || quotaStatus === "QUOTA_ERROR") {
    return "额度查询失败";
  }
  if (
    quotaStatus === "QUOTA_NOT_APPLICABLE" ||
    quotaStatus === "NO_QUOTA_ENDPOINT"
  ) {
    return "无额度接口";
  }
  if (quotaStatus === "QUOTA_NOT_CHECKED") return "额度未检查";
  if (quotaStatus === "QUOTA_NOT_RETURNED") return "未返回额度";
  if (quotaStatus === "QUOTA_ZERO") return "无可用额度";
  if (quotaStatus === "QUOTA_EXHAUSTED") return "额度已耗尽";
  if (quotaStatus) return labelOf(quotaStatusLabels, quotaStatus);
  return "—";
}

export default function FindingsPage() {
  const [items, setItems] = useState<Finding[]>([]);
  const [total, setTotal] = useState(0);
  const [page, setPage] = useState(1);
  const [q, setQ] = useState("");
  const [provider, setProvider] = useState("all");
  const [outcome, setOutcome] = useState("all");
  const [quotaStatus, setQuotaStatus] = useState("all");
  const [state, setState] = useState("all");
  const [scope, setScope] = useState("all");
  const [sortMode, setSortMode] = useState("priority");
  const [dedupeMode, setDedupeMode] = useState("key");
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const [selected, setSelected] = useState<Finding | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [revealed, setRevealed] = useState<{ raw_key: string; line_text: string } | null>(
    null,
  );
  const [revealLoading, setRevealLoading] = useState(false);
  const [stateSaving, setStateSaving] = useState(false);
  const [rawExportOpen, setRawExportOpen] = useState(false);
  const [selectedIds, setSelectedIds] = useState<Set<number>>(new Set());
  const [bulkBusy, setBulkBusy] = useState(false);
  const [providers, setProviders] = useState<Record<string, ProviderDefault>>(
    {},
  );
  const dynamicProviderOptions = Object.keys(providers).length
    ? Object.entries(providers)
        .map(([value, item]) => ({ value, label: item.name || providerLabels[value] || value }))
        .sort((a, b) => a.label.localeCompare(b.label, "zh-CN"))
    : providerOptions;
  const [manualMode, setManualMode] = useState("all");
  const [manualEndpoint, setManualEndpoint] = useState("");
  const [manualApiKey, setManualApiKey] = useState("");
  const [manualHeaders, setManualHeaders] = useState("");
  const [manualRoutesText, setManualRoutesText] = useState("");
  const [manualBusy, setManualBusy] = useState(false);
  const [manualPhase, setManualPhase] = useState<ManualPhase>("idle");
  const [manualError, setManualError] = useState("");
  const [manualTimeoutSeconds, setManualTimeoutSeconds] = useState(30);
  const [manualResult, setManualResult] =
    useState<ManualValidationResult | null>(null);
  const [bulkFeedback, setBulkFeedback] = useState<BulkFeedback | null>(null);
  const [bulkError, setBulkError] = useState("");

  function filters() {
    return {
      q,
      provider: provider === "all" ? "" : provider,
      display_status: outcome === "all" ? "" : outcome,
      include_deleted_runs: true,
      quota_status: quotaStatus === "all" ? "" : quotaStatus,
      state: state === "all" ? "" : state,
      scope: scope === "all" ? "" : scope,
      sort: sortMode,
    };
  }

  function load(nextPage = page, silent = false) {
    if (!silent) {
      setLoading(true);
      setError("");
    }
    api
      .findings({
        ...filters(),
        dedupe: dedupeMode,
        page: nextPage,
        page_size: PAGE_SIZE,
      })
      .then((result) => {
        setItems(result.items);
        setTotal(result.total);
        setPage(result.page);
      })
      .catch((exc) => {
        if (!silent) {
          setError(exc instanceof Error ? exc.message : "命中记录加载失败");
        }
      })
      .finally(() => {
        if (!silent) setLoading(false);
      });
  }

  useEffect(() => {
    load(1);
    // Filters intentionally trigger a fresh server query.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [provider, outcome, quotaStatus, state, scope, sortMode, dedupeMode]);

  useEffect(() => {
    setSelectedIds(new Set());
    setBulkFeedback(null);
    setBulkError("");
  }, [provider, outcome, quotaStatus, state, scope, sortMode, dedupeMode]);

  useEffect(() => {
    api
      .providers()
      .then((result) => setProviders(result.providers))
      .catch(() => undefined);
    api
      .settings()
      .then((settings) =>
        setManualTimeoutSeconds(settings.manual_validation_timeout ?? 30),
      )
      .catch(() => undefined);
  }, []);

  useEffect(() => {
    if (!selected) return;
    const defaults = providers[selected.provider];
    setManualMode("all");
    setManualRoutesText("");
    setManualEndpoint(defaultManualEndpoint("all", defaults));
    setManualHeaders("");
    setManualApiKey("");
    setManualError("");
    setManualPhase("idle");
    setManualResult(null);
  }, [selected?.id, providers]);

  useEffect(() => {
    const params = new URLSearchParams(window.location.search);
    const findingId = Number(params.get("finding_id") ?? "0");
    if (findingId > 0) {
      api
        .finding(findingId)
        .then(openFinding)
        .catch((exc) =>
          toast.error(exc instanceof Error ? exc.message : "指定命中记录不存在"),
        );
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useRealtimeRefresh(
    ["finding.updated", "run.event", "run.status", "validation.updated"],
    (event) => {
      load(page, true);
      const eventFindingId = Number(event.data.finding_id ?? 0);
      if (selected && (!eventFindingId || eventFindingId === selected.id)) {
        api
          .finding(selected.id)
          .then((detail) =>
            setSelected((current) => (current ? { ...current, ...detail } : current)),
          )
          .catch(() => undefined);
      }
    },
    350,
  );

  function toggleSelected(id: number) {
    setSelectedIds((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  function togglePageSelected() {
    setSelectedIds((current) => {
      const next = new Set(current);
      const allSelected = items.every((item) => next.has(item.id));
      for (const item of items) {
        if (allSelected) next.delete(item.id);
        else next.add(item.id);
      }
      return next;
    });
  }

  async function loadBulkValidationDetails(ids: number[]) {
    const unique = [...new Set(ids)].slice(0, 12);
    const rows = await Promise.all(
      unique.map(async (findingId) => {
        const page = await api
          .validations({ finding_id: findingId, page_size: 1 })
          .catch(() => null);
        const validation = page?.items[0];
        return validation ? ([findingId, validation] as const) : null;
      }),
    );
    return Object.fromEntries(
      rows.filter((row): row is readonly [number, Validation] => row !== null),
    );
  }

  async function bulkState(nextState: string) {
    if (!selectedIds.size) return;
    setBulkBusy(true);
    setBulkError("");
    try {
      const result = await api.bulkFindings({
        ids: [...selectedIds],
        action: "set_state",
        state: nextState,
      });
      toast.success(`已更新 ${result.updated} 条处置状态`);
      setBulkFeedback({
        action: "set_state",
        updated: result.updated,
        skipped: result.skipped ?? 0,
        items: [],
        details: {},
      });
      setSelectedIds(new Set());
      load(page, true);
    } catch (exc) {
      const message = exc instanceof Error ? exc.message : "批量处置失败";
      setBulkError(message);
      toast.error(message);
    } finally {
      setBulkBusy(false);
    }
  }

  async function bulkRevalidate(mode: "auto" | "quota" | "models" = "auto") {
    if (!selectedIds.size) return;
    setBulkBusy(true);
    setBulkError("");
    try {
      const result = await api.bulkFindings({
        ids: [...selectedIds],
        action: "revalidate",
        mode,
      });
      toast.success(
        `重新验证完成：更新 ${result.updated} 条，跳过 ${result.skipped ?? 0} 条`,
      );
      setBulkFeedback({
        action: "revalidate",
        mode,
        updated: result.updated,
        skipped: result.skipped ?? 0,
        items: result.items,
        details: {},
      });
      setSelectedIds(new Set());
      load(page, true);
      void loadBulkValidationDetails(
        result.items.map((item) => item.finding_id),
      ).then((details) =>
        setBulkFeedback((current) =>
          current?.action === "revalidate" ? { ...current, details } : current,
        ),
      );
    } catch (exc) {
      const message = exc instanceof Error ? exc.message : "批量验证失败";
      setBulkError(message);
      toast.error(message);
    } finally {
      setBulkBusy(false);
    }
  }

  const columns = useMemo<ColumnDef<Finding>[]>(
    () => [
      {
        id: "select",
        header: () => (
          <input
            type="checkbox"
            aria-label="选择当前页全部"
            checked={items.length > 0 && items.every((item) => selectedIds.has(item.id))}
            onChange={togglePageSelected}
            onClick={(event) => event.stopPropagation()}
          />
        ),
        cell: ({ row }) => (
          <input
            type="checkbox"
            aria-label={`选择命中 ${row.original.id}`}
            checked={selectedIds.has(row.original.id)}
            onChange={() => toggleSelected(row.original.id)}
            onClick={(event) => event.stopPropagation()}
          />
        ),
      },
      {
        id: "outcome",
        header: "Key 判定",
        cell: ({ row }) => (
          <StatusBadge
            value={findingOutcome(row.original)}
            labels={findingOutcomeLabels}
          />
        ),
      },
      {
        accessorKey: "state",
        header: "处置",
        cell: ({ row }) => (
          <StatusBadge
            value={row.original.state}
            labels={findingStateLabels}
          />
        ),
      },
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
        accessorKey: "masked_key",
        header: "Key（脱敏）",
        cell: ({ row }) => (
          <span className="flex max-w-44 items-center gap-1.5">
            <span
              className="truncate whitespace-nowrap font-mono text-xs"
              title={row.original.masked_key}
            >
              {row.original.masked_key}
            </span>
            {(row.original.occurrence_count ?? 1) > 1 ? (
              <Badge variant="outline" className="shrink-0 text-[10px]">
                ×{row.original.occurrence_count}
              </Badge>
            ) : null}
          </span>
        ),
      },
      {
        id: "quota",
        header: "额度",
        cell: ({ row }) => (
          <span className="block max-w-36 truncate text-xs text-muted-foreground">
            {quotaSummary(row.original)}
          </span>
        ),
      },
      {
        accessorKey: "repo",
        header: "来源仓库",
        cell: ({ row }) =>
          row.original.repo_url ? (
            <a
              className="block max-w-40 truncate text-primary hover:underline"
              href={row.original.repo_url}
              target="_blank"
              rel="noreferrer"
              title={row.original.repo}
              onClick={(event) => event.stopPropagation()}
            >
              {row.original.repo}
            </a>
          ) : (
            <span className="block max-w-40 truncate" title={row.original.repo}>
              {row.original.repo}
            </span>
          ),
      },
      {
        accessorKey: "path",
        header: "来源文件",
        cell: ({ row }) =>
          row.original.file_url ? (
            <a
              className="block max-w-48 truncate font-mono text-xs text-primary hover:underline"
              href={row.original.file_url}
              target="_blank"
              rel="noreferrer"
              title={`${row.original.path}:${row.original.line}`}
              onClick={(event) => event.stopPropagation()}
            >
              {row.original.path}:{row.original.line}
            </a>
          ) : (
            <span
              className="block max-w-48 truncate font-mono text-xs"
              title={`${row.original.path}:${row.original.line}`}
            >
              {row.original.path}:{row.original.line}
            </span>
          ),
      },
      {
        accessorKey: "created_at",
        header: "发现时间",
        cell: ({ row }) => (
          <span className="whitespace-nowrap text-xs text-muted-foreground">
            {formatDateTime(row.original.created_at)}
          </span>
        ),
      },
    ],
    [items, selectedIds],
  );

  async function openFinding(finding: Finding) {
    setSelected(finding);
    setManualResult(null);
    setRevealed(null);
    setDetailLoading(true);
    try {
      const [detail, validations] = await Promise.all([
        api.finding(finding.id),
        api.validations({ finding_id: finding.id, page_size: 1 }).catch(() => null),
      ]);
      setSelected({
        ...finding,
        ...detail,
        validation:
          detail.validation ??
          validations?.items.find((item) => item.finding_id === finding.id) ??
          finding.validation ??
          null,
      });
    } catch {
      setSelected(finding);
    } finally {
      setDetailLoading(false);
    }
  }

  async function reveal() {
    if (!selected) return;
    setRevealLoading(true);
    try {
      const result = await api.revealFinding(selected.id);
      setRevealed(result);
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "原始 Key 查看失败");
    } finally {
      setRevealLoading(false);
    }
  }

  async function copyRawKey() {
    if (!selected) return;
    try {
      const secret = revealed ?? (await api.revealFinding(selected.id));
      setRevealed(secret);
      await navigator.clipboard.writeText(secret.raw_key);
      toast.success("原始 Key 已复制");
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "复制失败");
    }
  }

  async function updateState(nextState: string) {
    if (!selected) return;
    setStateSaving(true);
    try {
      const updated = await api.setFindingState(selected.id, nextState);
      setSelected((current) => (current ? { ...current, ...updated } : current));
      setItems((current) =>
        current.map((item) =>
          item.id === updated.id ? { ...item, state: updated.state } : item,
        ),
      );
      toast.success("处理状态已更新");
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "状态更新失败");
    } finally {
      setStateSaving(false);
    }
  }

  async function runManualValidation() {
    if (!selected) return;
    let endpoint = manualEndpoint.trim();
    if (endpoint && manualEndpointError(endpoint)) {
      endpoint = "";
      setManualEndpoint("");
      setManualError("已忽略无效的 API 地址，使用厂商默认路由");
    }
    let headers: Record<string, string> = {};
    if (manualHeaders.trim()) {
      try {
        const parsed = JSON.parse(manualHeaders) as unknown;
        if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
          throw new Error("Headers 必须是 JSON 对象");
        }
        headers = Object.fromEntries(
          Object.entries(parsed as Record<string, unknown>).map(([key, value]) => [
            key,
            String(value),
          ]),
        );
      } catch (exc) {
        const message = exc instanceof Error ? exc.message : "Headers JSON 无效";
        setManualPhase("failed");
        setManualError(message);
        toast.error(message);
        return;
      }
    }
    setManualBusy(true);
    setManualPhase("submitting");
    setManualError("");
    setManualResult(null);
    const controller = new AbortController();
    const timeout = window.setTimeout(
      () => controller.abort(),
      (manualTimeoutSeconds + 5) * 1000,
    );
    try {
      setManualPhase("waiting");
      const result = await api.manualValidateFinding(selected.id, {
        mode: manualMode,
        endpoint,
        api_key: String(manualApiKey ?? "").trim(),
        headers,
        routes: parseManualRoutes(manualRoutesText),
      }, { signal: controller.signal });
      setManualResult(result.manual);
      setManualPhase("completed");
      setManualError(result.manual.error || "");
      setSelected((current) => (current ? { ...current, ...result.finding } : current));
      setItems((current) =>
        current.map((item) =>
          item.id === result.finding.id ? { ...item, ...result.finding } : item,
        ),
      );
      toast.success(
        result.manual.status === "VALID"
          ? "手动验证成功"
          : `手动验证结果：${result.manual.status}`,
      );
    } catch (exc) {
      const message =
        exc instanceof Error && exc.name === "AbortError"
          ? `手动验证超时（${manualTimeoutSeconds} 秒）：请检查 API 地址、网络或厂商响应`
          : exc instanceof Error
            ? exc.message
            : "手动验证失败";
      setManualPhase("failed");
      setManualError(message);
      toast.error(message);
    } finally {
      window.clearTimeout(timeout);
      setManualBusy(false);
    }
  }

  function downloadRaw() {
    setRawExportOpen(false);
    api
      .downloadRawFindings(filters())
      .catch((exc) => toast.error(exc instanceof Error ? exc.message : "原始 CSV 导出失败"));
  }

  const validation =
    selected?.validation ??
    (selected &&
    (selected.validation_status ||
      selected.quota_status ||
      selected.quota_limit)
      ? {
          status: selected.validation_status,
          method: selected.validation_method,
          http_status: selected.validation_http_status,
          endpoint: selected.validation_endpoint,
          quota_limit: selected.quota_limit,
          quota_used: selected.quota_used,
          quota_remaining: selected.quota_remaining,
          quota_status: selected.quota_status,
          quota_raw: selected.quota_raw,
          error: selected.validation_error,
          checked_at: selected.validation_checked_at,
        }
      : null);
  const fileUrl =
    selected?.file_url ||
    (selected
      ? `https://gitee.com/${selected.repo}/blob/${selected.file_ref || "master"}/${selected.path}#L${selected.line}`
      : "");
  const repoUrl = selected?.repo_url || (selected ? `https://gitee.com/${selected.repo}` : "");

  return (
    <div className="space-y-4">
      <PageHeader
        icon={KeyRound}
        title="命中结果"
        description="统一查看 AI Key 候选、假 Key、验证有效性、额度状态和完整来源链。"
        actions={
          <>
            <Button
              variant="outline"
              size="sm"
              render={
                <a
                  href={api.findingsExportUrl({
                    ...filters(),
                    masked: "true",
                  })}
                />
              }
            >
              <Download className="size-4" />
              导出脱敏 CSV
            </Button>
            <Button variant="outline" size="sm" onClick={() => setRawExportOpen(true)}>
              <Download className="size-4" />
              导出原始 CSV
            </Button>
          </>
        }
      />

      <FilterBar>
          <div className="relative min-w-56 flex-1 sm:max-w-sm">
            <Search className="pointer-events-none absolute left-2.5 top-1/2 size-4 -translate-y-1/2 text-muted-foreground" />
            <Input
              className="pl-8"
              placeholder="搜索仓库、Key、路径、指纹…"
              value={q}
              onChange={(event) => setQ(event.target.value)}
              onKeyDown={(event) => {
                if (event.key === "Enter") load(1);
              }}
            />
          </div>
          <FilterSelect
            value={outcome}
            onChange={setOutcome}
            allLabel="全部 Key 判定"
            options={findingOutcomeOptions}
            className="w-40"
            testId="finding-outcome-filter"
          />
          <FilterSelect
            value={quotaStatus}
            onChange={setQuotaStatus}
            allLabel="全部额度状态"
            options={Object.entries(quotaStatusLabels).map(([value, label]) => ({
              value,
              label,
            }))}
            className="w-44"
            testId="finding-quota-filter"
          />
          <FilterSelect
            value={provider}
            onChange={setProvider}
            allLabel="全部厂商"
            options={dynamicProviderOptions}
            className="w-44"
          />
          <FilterSelect
            value={state}
            onChange={setState}
            allLabel="全部处置"
            options={findingStateOptions}
            className="w-40"
          />
          <FilterSelect
            value={scope}
            onChange={setScope}
            allLabel="全部扫描范围"
            options={scopeOptions}
            className="w-40"
          />
          <Select
            value={sortMode}
            onValueChange={(value) => value && setSortMode(value)}
            items={[
              { value: "priority", label: "有效优先 · 额度最高" },
              { value: "quota", label: "额度从高到低" },
              { value: "newest", label: "最新发现" },
            ]}
          >
            <SelectTrigger className="w-48" data-testid="finding-sort">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value="priority">有效优先 · 额度最高</SelectItem>
              <SelectItem value="quota">额度从高到低</SelectItem>
              <SelectItem value="newest">最新发现</SelectItem>
            </SelectContent>
          </Select>
          <Select
            value={dedupeMode}
            onValueChange={(value) => value && setDedupeMode(value)}
            items={[
              { value: "key", label: "按 Key 去重" },
              { value: "occurrence", label: "全部出现位置" },
            ]}
          >
            <SelectTrigger className="w-40" data-testid="finding-dedupe">
              <SelectValue />
            </SelectTrigger>
            <SelectContent>
              <SelectItem value="key">按 Key 去重</SelectItem>
              <SelectItem value="occurrence">全部出现位置</SelectItem>
            </SelectContent>
          </Select>
          <Button variant="secondary" onClick={() => load(1)}>
            搜索
          </Button>
          <div className="w-full text-xs text-muted-foreground">
            默认隐藏假 Key、按 Key 去重，并按“有效优先、额度最高”排序。
            切换“全部出现位置”可查看同一 Key 的所有仓库/文件来源；导出始终保留全部来源。
          </div>
      </FilterBar>

      {selectedIds.size ? (
        <Card className="border-primary/30 bg-primary/5">
          <CardContent className="flex flex-wrap items-center gap-2 pt-6">
            <span className="mr-2 text-sm font-medium">
              已选 {selectedIds.size} 条
            </span>
            {bulkBusy ? (
              <span className="mr-2 inline-flex items-center gap-1.5 text-xs text-muted-foreground">
                <Loader2 className="size-3.5 animate-spin" />
                批量请求处理中…
              </span>
            ) : null}
            <Button
              size="sm"
              variant="outline"
              onClick={() => bulkState("handled")}
              disabled={bulkBusy}
            >
              标记已处理
            </Button>
            <Button
              size="sm"
              variant="outline"
              onClick={() => bulkState("ignored")}
              disabled={bulkBusy}
            >
              标记已忽略
            </Button>
            <Button
              size="sm"
              variant="outline"
              onClick={() => bulkState("false_positive")}
              disabled={bulkBusy}
            >
              标记误报
            </Button>
            <Button
              size="sm"
              variant="secondary"
              onClick={() => bulkRevalidate("auto")}
              disabled={bulkBusy}
            >
              <ShieldCheck className="size-4" />
              自动重新验证
            </Button>
            <Button
              size="sm"
              variant="outline"
              onClick={() => bulkRevalidate("quota")}
              disabled={bulkBusy}
            >
              批量查额度
            </Button>
            <Button
              size="sm"
              variant="outline"
              onClick={() => bulkRevalidate("models")}
              disabled={bulkBusy}
            >
              批量验证有效性
            </Button>
            <Button
              size="sm"
              variant="ghost"
              onClick={() => setSelectedIds(new Set())}
              disabled={bulkBusy}
            >
              取消选择
            </Button>
          </CardContent>
        </Card>
      ) : null}

      {bulkError ? (
        <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-destructive/30 bg-destructive/5 p-3 text-sm text-destructive">
          <span>批量验证失败：{bulkError}</span>
          <Button
            size="sm"
            variant="ghost"
            onClick={() => setBulkError("")}
          >
            关闭
          </Button>
        </div>
      ) : null}

      {bulkFeedback ? (
        <Card className="border-sky-500/30 bg-sky-500/5">
          <CardContent className="space-y-3 pt-6">
            <div className="flex flex-wrap items-center gap-2">
              <span className="text-sm font-semibold">
                {bulkFeedback.action === "revalidate"
                  ? "批量手动验证结果"
                  : "批量处置结果"}
              </span>
              <Badge variant="outline">
                更新 {bulkFeedback.updated} 条
              </Badge>
              <Badge variant="outline">
                跳过 {bulkFeedback.skipped} 条
              </Badge>
              {bulkFeedback.mode ? (
                <Badge variant="outline">
                  模式 {bulkFeedback.mode === "auto" ? "全部接口" : bulkFeedback.mode}
                </Badge>
              ) : null}
              <Button
                className="ml-auto"
                size="sm"
                variant="ghost"
                onClick={() => setBulkFeedback(null)}
              >
                关闭
              </Button>
            </div>

            {bulkFeedback.action === "revalidate" ? (
              <div className="space-y-2">
                {bulkFeedback.items.map((item) => {
                  const detail = bulkFeedback.details[item.finding_id];
                  const models = [
                    ...new Set(
                      (detail?.attempts ?? [])
                        .map((attempt) => attempt.model || "")
                        .filter(Boolean),
                    ),
                  ].slice(0, 4);
                  return (
                    <div
                      key={item.finding_id}
                      className="rounded-lg border bg-background p-3 text-xs"
                    >
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="font-mono">#{item.finding_id}</span>
                        <StatusBadge
                          value={detail?.display_status || item.status || "pending"}
                          labels={findingOutcomeLabels}
                        />
                        <span>
                          {labelOf(validationMethodLabels, detail?.method || item.method || "")}
                        </span>
                        <span className="font-mono">
                          HTTP {detail?.http_status || "—"}
                        </span>
                        <span className="text-muted-foreground">
                          尝试 {detail?.attempts?.length ?? 0} 次
                        </span>
                        {detail?.endpoint ? (
                          <span className="break-all font-mono text-muted-foreground">
                            {detail.endpoint}
                          </span>
                        ) : null}
                        {models.length ? (
                          <span className="font-mono text-muted-foreground">
                            模型 {models.join(" / ")}
                          </span>
                        ) : null}
                      </div>
                      {detail?.error ? (
                        <div className="mt-2 whitespace-pre-wrap text-destructive">
                          {detail.error}
                        </div>
                      ) : null}
                    </div>
                  );
                })}
                {bulkFeedback.updated > Object.keys(bulkFeedback.details).length ? (
                  <div className="text-xs text-muted-foreground">
                    仅前 12 条展示 HTTP 明细；其余记录已刷新到列表。
                  </div>
                ) : null}
              </div>
            ) : null}
          </CardContent>
        </Card>
      ) : null}

      {error ? <ErrorState message={error} onRetry={() => load(1)} /> : null}
      {loading ? (
        <LoadingState label="正在查询命中结果…" />
      ) : (
        <>
          <DataTable
            data={items}
            columns={columns}
            className="max-h-[70vh]"
            empty={
              <EmptyState
                title="暂无命中结果"
                description="扫描公开仓库后，命中和假 Key 都会保存在这里，并保留来源信息。"
              />
            }
            onRowClick={openFinding}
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
        onOpenChange={(open) => {
          if (!open) {
            setSelected(null);
            setRevealed(null);
          }
        }}
      >
        <SheetContent side="right" className="w-full overflow-y-auto sm:max-w-2xl">
          <SheetHeader>
            <SheetTitle>命中详情 #{selected?.id}</SheetTitle>
            <SheetDescription>
              所有来源字段、验证和额度记录集中展示；原 Key 查看与复制会写入审计日志。
            </SheetDescription>
          </SheetHeader>
          {detailLoading ? <LoadingState compact label="正在加载完整详情…" /> : null}
          {selected ? (
            <div className="space-y-6 px-4 pb-8">
              <div className="flex flex-wrap gap-2">
                <StatusBadge
                  value={findingOutcome(selected)}
                  labels={findingOutcomeLabels}
                />
                <StatusBadge value={selected.state} labels={findingStateLabels} />
                <span className="self-center text-sm text-muted-foreground">
                  {providers[selected.provider]?.name ||
                    labelOf(providerLabels, selected.provider)}
                </span>
              </div>

              <section className="rounded-xl border bg-muted/20 p-4">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div>
                    <div className="text-xs text-muted-foreground">Key 原值</div>
                    <div className="mt-1 break-all font-mono text-sm">
                      {revealed?.raw_key || selected.masked_key}
                    </div>
                  </div>
                  <div className="flex flex-wrap gap-2">
                    <Button
                      size="sm"
                      variant="outline"
                      onClick={reveal}
                      disabled={revealLoading}
                    >
                      {revealed ? <EyeOff className="size-4" /> : <Eye className="size-4" />}
                      {revealed ? "隐藏原值" : "查看原值"}
                    </Button>
                    <Button size="sm" variant="outline" onClick={copyRawKey}>
                      <Copy className="size-4" />
                      复制原 Key
                    </Button>
                  </div>
                </div>
                {revealed ? (
                  <div className="mt-2 flex flex-wrap gap-2">
                    <CopyButton value={revealed.line_text} label="复制原文行" size="sm" />
                    <Button
                      size="sm"
                      variant="ghost"
                      className="px-0 text-muted-foreground"
                      onClick={() => setRevealed(null)}
                    >
                      <EyeOff className="size-4" />
                      立即隐藏
                    </Button>
                  </div>
                ) : null}
              </section>

              <section className="space-y-3">
                <div className="flex items-center gap-2 text-sm font-semibold">
                  <Link2 className="size-4 text-primary" />
                  来源信息
                </div>
                <dl className="grid gap-4 rounded-xl border p-4 sm:grid-cols-2">
                  <InfoItem label="仓库">
                    <a
                      className="inline-flex items-center gap-1 text-primary hover:underline"
                      href={repoUrl}
                      target="_blank"
                      rel="noreferrer"
                    >
                      {selected.repo}
                      <ExternalLink className="size-3" />
                    </a>
                  </InfoItem>
                  <InfoItem label="来源类型">
                    {labelOf(repositorySourceLabels, selected.repo_source)}
                  </InfoItem>
                  <InfoItem label="文件">
                    <a
                      className="inline-flex items-center gap-1 break-all font-mono text-xs text-primary hover:underline"
                      href={fileUrl}
                      target="_blank"
                      rel="noreferrer"
                    >
                      {selected.path}:{selected.line}
                      <ExternalLink className="size-3 shrink-0" />
                    </a>
                  </InfoItem>
                  <InfoItem label="分支 / Commit">
                    <span className="font-mono text-xs">
                      {selected.file_ref || "默认分支"}
                    </span>
                  </InfoItem>
                  <InfoItem label="扫描范围">
                    {labelOf(scopeLabels, selected.scope)}
                  </InfoItem>
                  <InfoItem label="发现查询">
                    {selected.discovery_query || "—"}
                  </InfoItem>
                  <InfoItem label="Blob / Commit">
                    <span className="break-all font-mono text-xs">
                      {selected.blob_oid || "—"}
                    </span>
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
                  <InfoItem label="任务状态">
                    {labelOf(runStatusLabels, selected.run_status)}
                  </InfoItem>
                  <InfoItem label="指纹">
                    <span className="break-all font-mono text-xs">
                      {selected.fingerprint || "—"}
                    </span>
                  </InfoItem>
                  <InfoItem label="置信度">
                    {(selected.confidence ?? 0).toFixed(3)}
                  </InfoItem>
                  <InfoItem label="发现时间">
                    {formatDateTime(selected.created_at)}
                  </InfoItem>
                  <InfoItem label="匹配原因">
                    {selected.match_reason || "—"}
                  </InfoItem>
                  <InfoItem label="Base URL">
                    <span className="break-all font-mono text-xs">
                      {selected.credential_route?.base_url ||
                        selected.base_url_hint ||
                        "—"}
                    </span>
                  </InfoItem>
                  <InfoItem label="路由">
                    <span className="font-mono text-xs">
                      {selected.credential_route
                        ? `${selected.credential_route.route_origin || "official"} · ${selected.credential_route.region || "global"} · ${selected.credential_route.plan || "payg"}`
                        : selected.route_hint || "unknown"}
                    </span>
                  </InfoItem>
                  <InfoItem label="候选证据">
                    <span className="break-all text-xs">
                      {(selected.candidate_reasons || []).join(" / ") || "—"}
                    </span>
                  </InfoItem>
                  <InfoItem label="验证证据">
                    <span className="break-all font-mono text-xs">
                      {selected.verification_evidence
                        ? `${selected.verification_evidence.auth_status || "AUTH_UNCHECKED"} / ${selected.verification_evidence.capability_status || "CAPABILITY_UNPROVEN"} / HTTP ${selected.verification_evidence.http_status || 0}`
                        : "—"}
                    </span>
                  </InfoItem>
                </dl>
              </section>

              <section className="space-y-3">
                <div className="flex items-center gap-2 text-sm font-semibold">
                  <ShieldCheck className="size-4 text-primary" />
                  有效性与额度
                </div>
                <div className="rounded-xl border p-4">
                  {!validation &&
                  ["queued", "running", "stopping"].includes(
                    selected.run_status ?? "",
                  ) ? (
                    <div className="flex items-center gap-2 text-sm text-muted-foreground">
                      <ShieldCheck className="size-4 animate-pulse text-amber-500" />
                      独立验证层正在处理，结果会自动更新。
                    </div>
                  ) : validation ? (
                    <div className="space-y-3">
                      <dl className="grid gap-4 sm:grid-cols-3">
                        <InfoItem label="验证方式">
                          {labelOf(validationMethodLabels, validation.method)}
                        </InfoItem>
                        <InfoItem label="额度">
                          {validation.quota_summary || quotaSummary(selected)}
                          {validation.quota_kind ? (
                            <span className="ml-1 text-xs text-muted-foreground">
                              · {labelOf(quotaKindLabels, validation.quota_kind)}
                            </span>
                          ) : null}
                        </InfoItem>
                        <InfoItem label="检查时间">
                          {formatDateTime(validation.checked_at)}
                        </InfoItem>
                      </dl>
                      <details className="rounded-lg border bg-muted/20 p-3">
                        <summary className="cursor-pointer text-xs font-medium text-muted-foreground">
                          验证与额度技术详情
                        </summary>
                        <dl className="mt-3 grid gap-3 sm:grid-cols-2">
                          <InfoItem label="HTTP">
                            <span className="font-mono text-xs">
                              {validation.http_status || "—"}
                              {validation.verdict_channel
                                ? ` · ${validation.verdict_channel}`
                                : ""}
                            </span>
                            {validation.verdict_proven === false ? (
                              <span className="ml-1 text-xs text-amber-600">
                                （不能证明 Key 有效性）
                              </span>
                            ) : null}
                          </InfoItem>
                          <InfoItem label="延迟">
                            {validation.latency_ms ? `${validation.latency_ms} ms` : "—"}
                          </InfoItem>
                          <InfoItem label="验证端点">
                            <span className="break-all font-mono text-xs">
                              {validation.endpoint || "—"}
                            </span>
                          </InfoItem>
                          <InfoItem label="额度上限">
                            {displayJsonValue(validation.quota_limit)}
                          </InfoItem>
                          <InfoItem label="已用额度">
                            {displayJsonValue(validation.quota_used)}
                          </InfoItem>
                          <InfoItem label="剩余额度">
                            {displayJsonValue(validation.quota_remaining)}
                          </InfoItem>
                          {validation.error ? (
                            <div className="sm:col-span-2">
                              <InfoItem label="错误信息">
                                <span className="text-destructive">{validation.error}</span>
                              </InfoItem>
                            </div>
                          ) : null}
                          {validation.quota_raw ? (
                            <div className="sm:col-span-2">
                              <div className="text-xs text-muted-foreground">额度原始响应</div>
                              <pre className="mt-1 max-h-48 overflow-auto rounded-lg bg-background p-3 text-xs">
                                {displayJsonValue(validation.quota_raw)}
                              </pre>
                            </div>
                          ) : null}
                          <div className="sm:col-span-2">
                            <ValidationAttempts attempts={validation.attempts} />
                          </div>
                        </dl>
                      </details>
                    </div>
                  ) : (
                    <div className="flex items-start gap-3 text-sm">
                      <ShieldQuestion className="mt-0.5 size-4 text-amber-500" />
                      <div>
                        <div className="font-medium">等待独立验证层处理</div>
                        <p className="mt-1 text-xs text-muted-foreground">
                          验证层会自动查询额度；没有额度接口时会自动拉取模型列表，
                          并逐个发送最小请求，任一模型通过才确认可用。
                          结果写入后本页实时更新。
                        </p>
                      </div>
                    </div>
                  )}
                </div>
              </section>

              <section className="space-y-3">
                <div className="flex items-center gap-2 text-sm font-semibold">
                  <Play className="size-4 text-primary" />
                  手动验证
                </div>
                <div className="space-y-3 rounded-xl border p-4">
                  <div className="grid gap-3 sm:grid-cols-2">
                    <div className="space-y-2">
                      <Label>验证方式</Label>
                      <Select
                        value={manualMode}
                        onValueChange={(value) => {
                          if (!value) return;
                          setManualMode(value);
                          setManualRoutesText("");
                          const defaults = providers[selected.provider];
                          setManualEndpoint(
                            defaultManualEndpoint(value, defaults),
                          );
                        }}
                        items={[
                          { value: "all", label: "全部接口（额度优先）" },
                          { value: "quota", label: "仅额度接口" },
                          {
                            value: "models",
                            label: "仅模型接口",
                          },
                        ]}
                      >
                        <SelectTrigger
                          className="w-full"
                          data-testid="finding-manual-mode"
                        >
                          <SelectValue />
                        </SelectTrigger>
                        <SelectContent>
                          <SelectItem value="all">全部接口（额度优先）</SelectItem>
                          <SelectItem value="quota">仅额度接口</SelectItem>
                          <SelectItem value="models">仅模型接口</SelectItem>
                        </SelectContent>
                      </Select>
                    </div>
                    <div className="space-y-2">
                      <Label>API 地址</Label>
                      <Input
                        data-testid="finding-manual-endpoint"
                        type="url"
                        name="manual-endpoint-url"
                        autoComplete="url"
                        inputMode="url"
                        spellCheck={false}
                        value={manualEndpoint}
                        onChange={(event) => setManualEndpoint(event.target.value)}
                        placeholder="留空使用厂商默认 endpoint"
                        className="font-mono text-xs"
                      />
                    </div>
                    <div className="space-y-2">
                      <Label>临时 Key（可选）</Label>
                      <Input
                        type="password"
                        value={manualApiKey}
                        onChange={(event) => setManualApiKey(event.target.value)}
                        placeholder="留空使用当前 Key"
                        autoComplete="off"
                      />
                    </div>
                  </div>
                  <details className="rounded-lg border bg-muted/20 p-3">
                    <summary className="cursor-pointer text-xs font-medium text-muted-foreground">
                      自定义 Headers（JSON，可选）
                    </summary>
                    <Textarea
                      className="mt-2 font-mono text-xs"
                      rows={3}
                      value={manualHeaders}
                      onChange={(event) => setManualHeaders(event.target.value)}
                      placeholder={'{"X-Custom":"value"}'}
                    />
                    <Label className="mt-3 block">限定路由 URL（可选，逗号或换行分隔）</Label>
                    <Textarea
                      data-testid="finding-manual-routes"
                      className="mt-2 font-mono text-xs"
                      rows={2}
                      value={manualRoutesText}
                      onChange={(event) => setManualRoutesText(event.target.value)}
                      placeholder="留空则按后端厂商路由目录验证"
                    />
                  </details>
                  <div className="flex flex-wrap items-center gap-2">
                    <Button
                      data-testid="finding-manual-run"
                      size="sm"
                      onClick={runManualValidation}
                      disabled={manualBusy}
                    >
                      {manualBusy ? (
                        <Loader2 className="size-4 animate-spin" />
                      ) : (
                        <Play className="size-4" />
                      )}
                      立即手动验证
                    </Button>
                    <span className="text-xs text-muted-foreground">
                      默认 endpoint：
                      {manualMode === "quota"
                        ? providers[selected.provider]?.quota_url ||
                          "厂商默认额度接口"
                        : manualMode === "all"
                          ? "厂商全部额度与模型接口"
                          : providers[selected.provider]?.models_list_url ||
                            providers[selected.provider]?.models_url ||
                            "厂商默认模型列表"}
                    </span>
                  </div>

                  {manualPhase === "submitting" || manualPhase === "waiting" ? (
                    <div className="flex items-center gap-2 rounded-lg border border-amber-500/30 bg-amber-500/5 p-3 text-sm text-amber-700 dark:text-amber-300">
                      <Loader2 className="size-4 animate-spin" />
                      {manualPhase === "submitting"
                        ? "正在提交手动验证请求…"
                        : "请求已提交，等待 validation worker 返回状态…"}
                    </div>
                  ) : null}

                  {manualPhase === "failed" && manualError ? (
                    <div className="rounded-lg border border-destructive/30 bg-destructive/5 p-3 text-sm text-destructive">
                      {manualError}
                    </div>
                  ) : null}

                  {manualResult ? (
                    <div className="space-y-3 rounded-lg border bg-muted/20 p-3">
                      <div className="flex flex-wrap items-center gap-2">
                        <StatusBadge
                          value={manualResult.status}
                          labels={validationStatusLabels}
                        />
                        <span className="text-xs text-muted-foreground">
                          {labelOf(validationMethodLabels, manualResult.method)} ·
                          HTTP {manualResult.http_status || "—"} ·{" "}
                          {manualResult.latency_ms} ms
                        </span>
                      </div>
                      <dl className="grid gap-3 sm:grid-cols-2">
                        <InfoItem label="验证端点">
                          <span className="break-all font-mono text-xs">
                            {manualResult.endpoint || "—"}
                          </span>
                        </InfoItem>
                        <InfoItem label="Base URL / 路由">
                          <span className="break-all font-mono text-xs">
                            {selected.credential_route?.base_url ||
                              selected.base_url_hint ||
                              "厂商路由目录"}
                            {" · "}
                            {selected.credential_route
                              ? `${selected.credential_route.route_origin || "official"} / ${selected.credential_route.region || "global"} / ${selected.credential_route.plan || "payg"}`
                              : selected.route_hint || "auto"}
                          </span>
                        </InfoItem>
                        <InfoItem label="尝试次数">
                          {manualResult.attempts?.length ?? 0}
                        </InfoItem>
                        <InfoItem label="成功模型">
                          {manualResult.selected_model || "—"}
                        </InfoItem>
                      </dl>
                      <div className="text-sm">
                        额度：
                        {manualResult.quota_display ||
                          labelOf(quotaStatusLabels, manualResult.quota_status) ||
                          "—"}
                        {manualResult.quota_kind ? (
                          <span className="ml-1 text-xs text-muted-foreground">
                            · {labelOf(quotaKindLabels, manualResult.quota_kind)}
                          </span>
                        ) : null}
                      </div>
                      {manualResult.quota_status === "QUOTA_NOT_CHECKED" ? (
                        <div className="rounded-lg border border-sky-500/30 bg-sky-500/5 p-3 text-xs text-muted-foreground">
                          本次只验证了模型接口，没有查询额度。需要额度信息时请改用“全部接口（额度优先）”或“仅额度接口”。
                        </div>
                      ) : null}
                      {manualResult.models?.length ? (
                        <div className="space-y-1">
                          <div className="text-xs text-muted-foreground">
                            自动获取的模型列表（只读）
                          </div>
                          <div className="flex max-h-24 flex-wrap gap-1.5 overflow-auto">
                            {manualResult.models.slice(0, 60).map((model) => (
                              <span
                                key={model}
                                className="rounded-full border px-2 py-0.5 font-mono text-[11px]"
                              >
                                {model}
                              </span>
                            ))}
                          </div>
                          {manualResult.selected_model ? (
                            <div className="text-xs text-emerald-700 dark:text-emerald-400">
                              成功模型：{manualResult.selected_model}
                            </div>
                          ) : null}
                          {manualResult.failed_models?.length ? (
                            <div className="text-xs text-muted-foreground">
                              已探测未通过：{manualResult.failed_models.slice(0, 20).join("、")}
                              {manualResult.failed_models.length > 20 ? "…" : ""}
                            </div>
                          ) : null}
                        </div>
                      ) : null}
                      {manualResult.error ? (
                        <div className="text-xs text-destructive">
                          {manualResult.error}
                        </div>
                      ) : null}
                      <ValidationAttempts
                        attempts={manualResult.attempts}
                        defaultOpen
                      />
                      <details>
                        <summary className="cursor-pointer text-xs text-muted-foreground">
                          原始响应
                        </summary>
                        <pre className="mt-2 max-h-48 overflow-auto whitespace-pre-wrap rounded-lg bg-background p-3 text-xs">
                          {displayJsonValue(manualResult.raw_payload || manualResult.quota_raw)}
                        </pre>
                      </details>
                    </div>
                  ) : null}
                </div>
              </section>

              <section className="space-y-3">
                <div className="flex items-center gap-2 text-sm font-semibold">
                  <Fingerprint className="size-4 text-primary" />
                  判定信息
                </div>
                <div className="rounded-xl border p-4">
                  <div className="text-xs text-muted-foreground">假 Key / 风险原因</div>
                  <div className="mt-2 flex flex-wrap gap-1.5">
                    {(selected.reasons ?? []).length ? (
                      (selected.reasons ?? []).map((reason) => (
                        <Badge key={reason} variant="outline">
                          {displayReason(reason)}
                        </Badge>
                      ))
                    ) : (
                      <span className="text-sm text-muted-foreground">
                        未命中明显假 Key 过滤
                      </span>
                    )}
                  </div>
                  <div className="mt-4 flex flex-wrap gap-2">
                    <CopyButton value={selected.fingerprint} label="复制指纹" />
                    <CopyButton
                      value={`${selected.repo}/${selected.path}:${selected.line}`}
                      label="复制来源路径"
                    />
                    <CopyButton value={selected.masked_key} label="复制脱敏 Key" />
                  </div>
                </div>
              </section>

              <section className="space-y-3 rounded-xl border p-4">
                <div className="flex items-center gap-2 text-sm font-semibold">
                  <FileCode2 className="size-4 text-primary" />
                  处理状态
                </div>
                <div className="flex flex-wrap items-end gap-2">
                  <div className="min-w-44 space-y-2">
                    <Label>标记为</Label>
                    <Select
                      value={selected.state}
                      onValueChange={(value) => value && updateState(String(value))}
                      items={findingStateOptions}
                    >
                      <SelectTrigger data-testid="finding-state-trigger">
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        {findingStateOptions.map((option) => (
                          <SelectItem key={option.value} value={option.value}>
                            {option.label}
                          </SelectItem>
                        ))}
                      </SelectContent>
                    </Select>
                  </div>
                  <span className="pb-2 text-xs text-muted-foreground">
                    {stateSaving ? "正在保存…" : "状态修改立即生效"}
                  </span>
                </div>
              </section>
            </div>
          ) : null}
        </SheetContent>
      </Sheet>

      <ConfirmDialog
        open={rawExportOpen}
        onOpenChange={setRawExportOpen}
        title="导出原始 Key？"
        description="导出文件包含未脱敏 Key，操作会写入审计日志。请确认当前筛选条件正确。"
        confirmLabel="确认导出"
        danger
        onConfirm={downloadRaw}
      />
    </div>
  );
}
