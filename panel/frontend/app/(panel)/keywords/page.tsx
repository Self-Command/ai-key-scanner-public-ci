"use client";

import type { ColumnDef } from "@tanstack/react-table";
import {
  Binary,
  BookOpen,
  Download,
  FlaskConical,
  Loader2,
  Plus,
  RefreshCw,
  Save,
  Search,
  Settings2,
  Sparkles,
  Target,
  TrendingUp,
  Undo2,
  Upload,
  X,
} from "lucide-react";
import { useEffect, useState } from "react";
import { toast } from "sonner";

import { DataTable } from "@/components/data-table";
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
import { Label } from "@/components/ui/label";
import { Switch } from "@/components/ui/switch";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { Textarea } from "@/components/ui/textarea";
import {
  EmptyState,
  ErrorState,
  FilterBar,
  FilterSelect,
  LoadingState,
  MetricCard,
  PageHeader,
  Pagination,
  StatusBadge,
} from "@/components/ui-kit";
import { api } from "@/lib/api";
import { useRealtimeRefresh } from "@/components/realtime-provider";
import { normalizeKeywordSnapshot } from "@/lib/keyword-snapshot";
import {
  formatDateTime,
  runStatusLabels,
  scanModeLabels,
  shortId,
} from "@/lib/labels";
import { cn } from "@/lib/utils";
import type {
  KeywordCatalog,
  KeywordConfig,
  KeywordLiveResponse,
  KeywordSnapshotItem,
} from "@/lib/types";

const PAGE_SIZE = 50;
const activeStatuses = new Set(["queued", "running", "stopping"]);

const keywordStatusLabels: Record<string, string> = {
  active: "活跃",
  unused: "未使用",
  cooldown: "冷却中",
  barren: "零产出",
  low_quality: "低质量",
  disabled: "已禁用",
};

const keywordStatusOptions = Object.entries(keywordStatusLabels).map(
  ([value, label]) => ({ value, label }),
);

const sourceLabels: Record<string, string> = {
  builtin: "内置",
  custom: "自定义",
  manifest: "Magpie",
  env: "环境变量",
  host: "端点 Host",
  model: "模型名",
  context: "仓库上下文",
  compat: "兼容项目",
  learned: "学习 / 变异",
};

type DraftConfig = {
  customQueriesText: string;
  customSuffixesText: string;
  disabledQueriesText: string;
  batchSize: number;
  exploreRatio: number;
  barrenRounds: number;
  lowQualityRate: number;
  cooldownRounds: number;
  autoReplenish: boolean;
  replenishRounds: number;
  replenishBatch: number;
  maxQueries: number;
  maxStalledRounds: number;
  contextMining: boolean;
  windowWidening: boolean;
  widenStepDays: number;
  maxSinceDays: number;
  quality: Record<string, number>;
};

const defaultQuality: Record<string, number> = {
  base: 0.2,
  survivor: 0.8,
  valid: 2,
  high_value: 20,
  no_valid_capability: 0.35,
};

const strategyPresets = [
  {
    id: "steady",
    label: "稳健少打扰",
    description: "更少查询、更低探索，适合持续后台运行。",
    values: {
      batchSize: 6,
      exploreRatio: 0.15,
      barrenRounds: 1,
      lowQualityRate: 0.02,
      cooldownRounds: 12,
    },
  },
  {
    id: "balanced",
    label: "平衡推荐",
    description: "默认节奏，兼顾覆盖与 API 消耗。",
    values: {
      batchSize: 8,
      exploreRatio: 0.3,
      barrenRounds: 2,
      lowQualityRate: 0.03,
      cooldownRounds: 8,
    },
  },
  {
    id: "aggressive",
    label: "激进扩量",
    description: "更多查询和探索，适合短时间补量。",
    values: {
      batchSize: 14,
      exploreRatio: 0.5,
      barrenRounds: 3,
      lowQualityRate: 0.06,
      cooldownRounds: 5,
    },
  },
  {
    id: "high-value",
    label: "只挖高价值",
    description: "减少探索，快速冷却低质量词。",
    values: {
      batchSize: 6,
      exploreRatio: 0.08,
      barrenRounds: 1,
      lowQualityRate: 0.15,
      cooldownRounds: 20,
    },
  },
] as const;

const queryPacks = [
  {
    label: "OpenAI / Claude",
    queries: ["openai api key", "claude api key", "anthropic api key"],
  },
  {
    label: "国内厂商",
    queries: [
      "deepseek api key",
      "moonshot api key",
      "zhipu api key",
      "siliconflow api key",
      "dashscope api key",
    ],
  },
  {
    label: "代理 / 中转",
    queries: ["openai proxy", "claude relay", "api relay", "base_url api key"],
  },
  {
    label: "环境变量",
    queries: [
      "OPENAI_API_KEY",
      "ANTHROPIC_API_KEY",
      "DEEPSEEK_API_KEY",
      "MOONSHOT_API_KEY",
    ],
  },
] as const;

function configToDraft(config: KeywordConfig): DraftConfig {
  return {
    customQueriesText: config.custom_queries.join("\n"),
    customSuffixesText: config.custom_suffixes.join("\n"),
    disabledQueriesText: config.disabled_queries.join("\n"),
    batchSize: config.batch_size,
    exploreRatio: config.explore_ratio,
    barrenRounds: config.barren_rounds,
    lowQualityRate: config.low_quality_rate,
    cooldownRounds: config.cooldown_rounds,
    autoReplenish: config.auto_replenish,
    replenishRounds: config.replenish_rounds,
    replenishBatch: config.replenish_batch,
    maxQueries: config.max_queries,
    maxStalledRounds: config.max_stalled_rounds,
    contextMining: config.context_mining,
    windowWidening: config.window_widening,
    widenStepDays: config.widen_step_days,
    maxSinceDays: config.max_since_days,
    quality: { ...defaultQuality, ...config.quality },
  };
}

function splitLines(value: string): string[] {
  return value
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
}

function splitSuffixes(value: string): string[] {
  return value
    .split(/\r?\n/)
    .map((line) => line.trimEnd())
    .filter(Boolean)
    .map((line) => (line.startsWith(" ") ? line : ` ${line}`));
}

function summaryNumber(live: KeywordLiveResponse | null, key: string): number {
  const value = live?.snapshot?.summary?.[key];
  return typeof value === "number" ? value : 0;
}

export default function KeywordsPage() {
  const [live, setLive] = useState<KeywordLiveResponse | null>(null);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState("");
  const [activeRunId, setActiveRunId] = useState("");
  const [selectedRun, setSelectedRun] = useState("all");
  const [runOptions, setRunOptions] = useState<
    { value: string; label: string }[]
  >([]);
  const [q, setQ] = useState("");
  const [statusFilter, setStatusFilter] = useState("all");
  const [page, setPage] = useState(1);
  const [draft, setDraft] = useState<DraftConfig>(configToDraft({
    custom_queries: [],
    custom_suffixes: [],
    disabled_queries: [],
    batch_size: 8,
    explore_ratio: 0.3,
    barren_rounds: 2,
    low_quality_rate: 0.03,
    cooldown_rounds: 8,
    auto_replenish: true,
    replenish_rounds: 20,
    replenish_batch: 16,
    max_queries: 5000,
    max_stalled_rounds: 3,
    context_mining: true,
    window_widening: false,
    widen_step_days: 30,
    max_since_days: 365,
    quality: defaultQuality,
  }));
  const [dirty, setDirty] = useState(false);
  const [applyToRun, setApplyToRun] = useState(true);
  const [saving, setSaving] = useState(false);
  const [configLoaded, setConfigLoaded] = useState(false);
  const [newQuery, setNewQuery] = useState("");
  const [newSuffix, setNewSuffix] = useState("");
  const [sourceFilter, setSourceFilter] = useState("all");
  const [activeStrategy, setActiveStrategy] = useState<string | null>(null);

  function loadLive(target = "", silent = false, forceDraft = false) {
    if (!silent) {
      setLoading(true);
      setError("");
    }
    api
      .keywordLive(target)
      .then((result) => {
        setLive({
          ...result,
          snapshot: normalizeKeywordSnapshot(result.snapshot, result.config),
        });
        setActiveRunId(result.run?.id ?? "");
        setSelectedRun(target || "all");
        if ((!dirty || forceDraft) && result.config) {
          setDraft(configToDraft(result.config));
          setConfigLoaded(true);
        }
      })
      .catch((exc) => {
        if (!silent) {
          setError(exc instanceof Error ? exc.message : "关键词引擎加载失败");
        }
      })
      .finally(() => {
        if (!silent) setLoading(false);
      });
  }

  useEffect(() => {
    loadLive("");
    api
      .runs({ page_size: 30 })
      .then((result) => {
        setRunOptions(
          result.items.map((run) => ({
            value: run.id,
            label: `${shortId(run.id, 10)} · ${
              scanModeLabels[run.params.scan_mode] ?? run.params.scan_mode
            } · ${runStatusLabels[run.status] ?? run.status}`,
          })),
        );
      })
      .catch(() => undefined);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  useEffect(() => {
    if (!live?.run || !activeStatuses.has(live.run.status)) return;
    const timer = window.setInterval(
      () => loadLive(activeRunId, true),
      4_000,
    );
    return () => window.clearInterval(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeRunId, live?.run?.status]);

  useEffect(() => {
    setPage(1);
  }, [q, statusFilter]);

  useRealtimeRefresh(
    ["keyword.updated", "run.progress", "run.status", "validation.updated"],
    () => loadLive(activeRunId, true),
    500,
  );

  function buildPayload(
    nextDraft: DraftConfig,
    overrides: Partial<KeywordConfig> = {},
  ): KeywordConfig & { apply_to_run_id?: string } {
    return {
      custom_queries: splitLines(nextDraft.customQueriesText),
      custom_suffixes: splitSuffixes(nextDraft.customSuffixesText),
      disabled_queries: splitLines(nextDraft.disabledQueriesText),
      batch_size: Math.max(1, Number(nextDraft.batchSize) || 1),
      explore_ratio: Math.max(0, Math.min(1, Number(nextDraft.exploreRatio) || 0)),
      barren_rounds: Math.max(1, Number(nextDraft.barrenRounds) || 1),
      low_quality_rate: Math.max(
        0,
        Math.min(1, Number(nextDraft.lowQualityRate) || 0),
      ),
      cooldown_rounds: Math.max(1, Number(nextDraft.cooldownRounds) || 1),
      auto_replenish: Boolean(nextDraft.autoReplenish),
      replenish_rounds: Math.max(0, Number(nextDraft.replenishRounds) || 0),
      replenish_batch: Math.max(1, Number(nextDraft.replenishBatch) || 1),
      max_queries: Math.max(1, Number(nextDraft.maxQueries) || 1),
      max_stalled_rounds: Math.max(
        1,
        Number(nextDraft.maxStalledRounds) || 1,
      ),
      context_mining: Boolean(nextDraft.contextMining),
      window_widening: Boolean(nextDraft.windowWidening),
      widen_step_days: Math.max(1, Number(nextDraft.widenStepDays) || 1),
      max_since_days: Math.max(1, Number(nextDraft.maxSinceDays) || 1),
      quality: { ...defaultQuality, ...nextDraft.quality },
      apply_to_run_id:
        applyToRun && live?.run?.id ? live.run.id : undefined,
      ...overrides,
    };
  }

  async function saveConfig(
    nextDraft = draft,
    overrides: Partial<KeywordConfig> = {},
  ) {
    setSaving(true);
    try {
      const saved = await api.updateKeywordConfig(
        buildPayload(nextDraft, overrides),
      );
      setDraft(configToDraft(saved));
      setDirty(false);
      toast.success(
        applyToRun && live?.run?.id
          ? "关键词配置已保存，并通知当前运行任务热加载"
          : "关键词配置已保存，将用于后续扫描",
      );
      loadLive(activeRunId, true, true);
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "关键词配置保存失败");
    } finally {
      setSaving(false);
    }
  }

  async function toggleDisabled(item: KeywordSnapshotItem) {
    const current = splitLines(draft.disabledQueriesText);
    const disabled = current.some(
      (query) => query.toLowerCase() === item.query.toLowerCase(),
    );
    const next = disabled
      ? current.filter(
          (query) => query.toLowerCase() !== item.query.toLowerCase(),
        )
      : [...current, item.query];
    const nextDraft = { ...draft, disabledQueriesText: next.join("\n") };
    setDraft(nextDraft);
    setDirty(true);
    await saveConfig(nextDraft, { disabled_queries: next });
  }

  function resetDraft() {
    if (!live?.config) return;
    setDraft(configToDraft(live.config));
    setDirty(false);
    toast.success("已恢复为当前生效配置");
  }

  function restoreBuiltin() {
    setDraft({
      customQueriesText: "",
      customSuffixesText: "",
      disabledQueriesText: "",
      batchSize: 8,
      exploreRatio: 0.3,
      barrenRounds: 2,
      lowQualityRate: 0.03,
      cooldownRounds: 8,
      autoReplenish: true,
      replenishRounds: 20,
      replenishBatch: 16,
      maxQueries: 5000,
      maxStalledRounds: 3,
      contextMining: true,
      windowWidening: false,
      widenStepDays: 30,
      maxSinceDays: 365,
      quality: { ...defaultQuality },
    });
    setDirty(true);
    toast.success("已填入内置默认策略，点击保存后生效");
  }

  function updateDraft(patch: Partial<DraftConfig>) {
    setDraft((current) => ({ ...current, ...patch }));
    setDirty(true);
    setActiveStrategy(null);
  }

  function addCustomQueries(values: string[]) {
    const current = splitLines(draft.customQueriesText);
    const next = Array.from(
      new Map(
        [...current, ...values]
          .map((value) => value.trim())
          .filter(Boolean)
          .map((value) => [value.toLowerCase(), value]),
      ).values(),
    );
    updateDraft({ customQueriesText: next.join("\n") });
  }

  function removeCustomQuery(value: string) {
    updateDraft({
      customQueriesText: splitLines(draft.customQueriesText)
        .filter((item) => item.toLowerCase() !== value.toLowerCase())
        .join("\n"),
    });
  }

  function addCustomSuffixes(values: string[]) {
    const current = splitSuffixes(draft.customSuffixesText);
    const next = Array.from(
      new Map(
        [...current, ...values]
          .map((value) => value.trimEnd())
          .filter(Boolean)
          .map((value) => [value.trim().toLowerCase(), value]),
      ).values(),
    );
    updateDraft({ customSuffixesText: next.join("\n") });
  }

  function removeCustomSuffix(value: string) {
    updateDraft({
      customSuffixesText: splitSuffixes(draft.customSuffixesText)
        .filter(
          (item) => item.trim().toLowerCase() !== value.trim().toLowerCase(),
        )
        .join("\n"),
    });
  }

  function applyStrategy(preset: (typeof strategyPresets)[number]) {
    setDraft((current) => ({ ...current, ...preset.values }));
    setDirty(true);
    setActiveStrategy(preset.id);
    toast.success(`已套用“${preset.label}”策略，保存后生效`);
  }

  async function bulkDisable(statuses: string[]) {
    const targets = snapshotItems
      .filter((item) => statuses.includes(item.status))
      .map((item) => item.query);
    if (!targets.length) {
      toast.info("当前没有符合条件的查询词");
      return;
    }
    const current = splitLines(draft.disabledQueriesText);
    const next = Array.from(
      new Map(
        [...current, ...targets].map((value) => [value.toLowerCase(), value]),
      ).values(),
    );
    const nextDraft = { ...draft, disabledQueriesText: next.join("\n") };
    setDraft(nextDraft);
    setDirty(true);
    await saveConfig(nextDraft, { disabled_queries: next });
  }

  async function restoreAllDisabled() {
    const nextDraft = { ...draft, disabledQueriesText: "" };
    setDraft(nextDraft);
    setDirty(true);
    await saveConfig(nextDraft, { disabled_queries: [] });
  }

  function toggleGroup(values: string[], disable: boolean) {
    const current = splitLines(draft.disabledQueriesText);
    const lowered = new Set(values.map((value) => value.toLowerCase()));
    const next = disable
      ? Array.from(
          new Map(
            [...current, ...values].map((value) => [
              value.toLowerCase(),
              value,
            ]),
          ).values(),
        )
      : current.filter((value) => !lowered.has(value.toLowerCase()));
    updateDraft({ disabledQueriesText: next.join("\n") });
  }

  function exportConfig() {
    const payload = {
      config: buildPayload(draft),
      catalog: live?.catalog ?? null,
      exported_at: new Date().toISOString(),
    };
    const blob = new Blob([JSON.stringify(payload, null, 2)], {
      type: "application/json",
    });
    const link = document.createElement("a");
    link.href = URL.createObjectURL(blob);
    link.download = "keyword-engine-config.json";
    link.click();
    URL.revokeObjectURL(link.href);
  }

  async function importConfig(file: File) {
    try {
      const payload = JSON.parse(await file.text()) as Partial<KeywordConfig> & {
        config?: Partial<KeywordConfig>;
      };
      const config: Partial<KeywordConfig> = payload.config ?? payload;
      setDraft(
        configToDraft({
          custom_queries: config.custom_queries ?? [],
          custom_suffixes: config.custom_suffixes ?? [],
          disabled_queries: config.disabled_queries ?? [],
          batch_size: config.batch_size ?? 8,
          explore_ratio: config.explore_ratio ?? 0.3,
          barren_rounds: config.barren_rounds ?? 2,
          low_quality_rate: config.low_quality_rate ?? 0.03,
          cooldown_rounds: config.cooldown_rounds ?? 8,
          auto_replenish: config.auto_replenish ?? true,
          replenish_rounds: config.replenish_rounds ?? 20,
          replenish_batch: config.replenish_batch ?? 16,
          max_queries: config.max_queries ?? 5000,
          max_stalled_rounds: config.max_stalled_rounds ?? 3,
          context_mining: config.context_mining ?? true,
          window_widening: config.window_widening ?? false,
          widen_step_days: config.widen_step_days ?? 30,
          max_since_days: config.max_since_days ?? 365,
          quality: { ...defaultQuality, ...(config.quality ?? {}) },
        }),
      );
      setDirty(true);
      toast.success("配置已导入，请检查后保存");
    } catch {
      toast.error("配置文件不是有效 JSON");
    }
  }

  const snapshotItems = live?.snapshot?.queries ?? [];
  const disabledSet = new Set(
    splitLines(draft.disabledQueriesText).map((value) => value.toLowerCase()),
  );
  const customQueries = splitLines(draft.customQueriesText);
  const customSuffixes = splitSuffixes(draft.customSuffixesText);
  const filtered = snapshotItems.filter((item) => {
    if (statusFilter !== "all" && item.status !== statusFilter) return false;
    if (sourceFilter !== "all" && item.source !== sourceFilter) return false;
    if (q && !item.query.toLowerCase().includes(q.toLowerCase())) return false;
    return true;
  });
  const pageItems = filtered.slice(
    (page - 1) * PAGE_SIZE,
    page * PAGE_SIZE,
  );
  const runActive = live?.run ? activeStatuses.has(live.run.status) : false;

  const columns: ColumnDef<KeywordSnapshotItem>[] = [
    {
      accessorKey: "query",
      header: "查询词",
      cell: ({ row }) => (
        <span className="font-medium">{row.original.query}</span>
      ),
    },
    {
      accessorKey: "status",
      header: "状态",
      cell: ({ row }) => (
        <StatusBadge
          value={row.original.status}
          labels={keywordStatusLabels}
        />
      ),
    },
    {
      accessorKey: "source",
      header: "来源",
      cell: ({ row }) => (
        <Badge variant="outline">
          {sourceLabels[row.original.source] ?? row.original.source}
        </Badge>
      ),
    },
    {
      accessorKey: "score",
      header: "质量分",
      cell: ({ row }) => (
        <span className="font-mono text-xs">{row.original.score.toFixed(3)}</span>
      ),
    },
    { accessorKey: "runs", header: "运行" },
    { accessorKey: "hits", header: "新增仓库" },
    { accessorKey: "survivors", header: "存活" },
    { accessorKey: "valid", header: "有效" },
    {
      accessorKey: "cooldown",
      header: "冷却",
      cell: ({ row }) => (
        <span className="text-xs">
          {row.original.cooldown > 0 ? `${row.original.cooldown} 轮` : "—"}
        </span>
      ),
    },
    {
      accessorKey: "last_hit",
      header: "最后命中",
      cell: ({ row }) => (
        <span className="whitespace-nowrap text-xs text-muted-foreground">
          {row.original.last_hit ? formatDateTime(row.original.last_hit) : "—"}
        </span>
      ),
    },
    {
      id: "actions",
      header: "参与调整",
      cell: ({ row }) => {
        const disabled = row.original.status === "disabled";
        return (
          <Button
            variant="ghost"
            size="sm"
            onClick={(event) => {
              event.stopPropagation();
              void toggleDisabled(row.original);
            }}
            disabled={saving}
          >
            {disabled ? "启用" : "禁用"}
          </Button>
        );
      },
    },
  ];

  return (
    <div className="space-y-5">
      <PageHeader
        icon={Search}
        title="关键词引擎"
        description="实时查看反馈式关键词词库、命中、存活和有效反馈；内置词、变异词和用户自定义词都在同一引擎中动态运行。"
        actions={
          <Button
            variant="outline"
            size="sm"
            onClick={() =>
              loadLive(selectedRun === "all" ? activeRunId : selectedRun)
            }
            disabled={loading}
          >
            <RefreshCw className={loading ? "size-4 animate-spin" : "size-4"} />
            刷新
          </Button>
        }
      />

      <Card>
        <CardContent className="flex flex-wrap items-end gap-2 pt-6">
          <FilterSelect
            value={selectedRun}
            onChange={(value) => loadLive(value === "all" ? "" : value)}
            allLabel="自动跟随运行中任务"
            options={runOptions}
            className="w-full min-w-64 sm:w-96"
          />
          <Button
            variant="outline"
            onClick={() => loadLive(selectedRun === "all" ? "" : selectedRun)}
          >
            <RefreshCw className="size-4" />
            刷新任务
          </Button>
          <Button
            variant="ghost"
            onClick={() => loadLive("")}
          >
            自动跟随
          </Button>
          {live?.run ? (
            <div className="flex items-center gap-2 rounded-lg border bg-muted/20 px-3 py-2 text-sm">
              <span className="font-mono text-xs">{live.run.id}</span>
              <StatusBadge value={live.run.status} labels={runStatusLabels} />
              {runActive ? (
                <span className="text-xs text-emerald-600 dark:text-emerald-400">
                  实时
                </span>
              ) : null}
            </div>
          ) : null}
          {live?.updated_at ? (
            <span className="text-xs text-muted-foreground">
              引擎快照：{formatDateTime(live.updated_at)}
            </span>
          ) : null}
        </CardContent>
      </Card>

      {error ? (
        <ErrorState message={error} onRetry={() => loadLive(activeRunId)} />
      ) : null}
      {loading && !live ? (
        <LoadingState label="正在加载关键词引擎…" />
      ) : null}

      <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4">
        <MetricCard
          icon={Binary}
          label="引擎词库"
          value={summaryNumber(live, "queries")}
          hint={`活跃 ${summaryNumber(live, "active")} · 自定义 ${summaryNumber(live, "custom")}`}
        />
        <MetricCard
          icon={TrendingUp}
          label="累计新增仓库"
          value={summaryNumber(live, "total_hits")}
          hint={`已执行查询 ${summaryNumber(live, "total_runs")} 次`}
          tone="text-sky-500"
        />
        <MetricCard
          icon={Target}
          label="累计存活 Key"
          value={summaryNumber(live, "total_survivors")}
          hint={`有效 ${summaryNumber(live, "total_valid")}`}
          tone="text-emerald-500"
        />
        <MetricCard
          icon={FlaskConical}
          label="冷却 / 零产出"
          value={`${summaryNumber(live, "cooldown")} / ${summaryNumber(live, "barren")}`}
          hint={`低质量 ${summaryNumber(live, "low_quality")} · 禁用 ${summaryNumber(live, "disabled")}`}
          tone="text-amber-500"
        />
      </div>

      {live?.snapshot?.replenishment ? (
        <div className="flex flex-wrap items-center gap-x-4 gap-y-1 rounded-xl border bg-muted/20 px-3 py-2 text-xs text-muted-foreground">
          <span>
            自动补词：{live.snapshot.replenishment.rounds_used}/
            {live.snapshot.replenishment.rounds_limit} 轮
          </span>
          <span>generation {live.snapshot.replenishment.generation}</span>
          <span>连续停滞 {live.snapshot.replenishment.stalled_rounds} 轮</span>
          <span>
            时间窗口 generation{" "}
            {live.snapshot.replenishment.window_generation ?? 0}
          </span>
          <span>
            状态：
            {live.snapshot.replenishment.terminal_reason ||
              (live.run && activeStatuses.has(live.run.status)
                ? "运行中"
                : "正常")}
          </span>
          {live.snapshot.replenishment.terminal_reason ? (
            <span className="text-amber-600 dark:text-amber-400">
              可补充关键词、扩大时间范围或降低目标
            </span>
          ) : null}
        </div>
      ) : null}

      <Tabs defaultValue="live">
        <TabsList variant="line" className="w-full justify-start border-b pb-2">
          <TabsTrigger value="live">
            <ActivityIcon />
            实时引擎
          </TabsTrigger>
          <TabsTrigger value="library">
            <BookOpen className="size-4" />
            全量词库
          </TabsTrigger>
          <TabsTrigger value="customize">
            <Settings2 className="size-4" />
            客制化
          </TabsTrigger>
        </TabsList>

        <TabsContent value="live" className="space-y-4 pt-4">
          <FilterBar
            actions={
              <span className="text-xs text-muted-foreground">
                当前引擎 {snapshotItems.length} 条 · 筛选后 {filtered.length} 条
              </span>
            }
          >
              <div className="relative min-w-56 flex-1 sm:max-w-sm">
                <Search className="pointer-events-none absolute left-2.5 top-1/2 size-4 -translate-y-1/2 text-muted-foreground" />
                <Input
                  className="pl-8"
                  value={q}
                  onChange={(event) => setQ(event.target.value)}
                  placeholder="搜索当前引擎词库…"
                />
              </div>
              <FilterSelect
                value={statusFilter}
                onChange={setStatusFilter}
                allLabel="全部状态"
                options={keywordStatusOptions}
                className="w-40"
              />
              <FilterSelect
                value={sourceFilter}
                onChange={setSourceFilter}
                allLabel="全部来源"
                options={Object.entries(sourceLabels).map(([value, label]) => ({
                  value,
                  label,
                }))}
                className="w-36"
              />
              <Button
                variant="outline"
                size="sm"
                onClick={() => void bulkDisable(["barren"])}
                disabled={saving || snapshotItems.length === 0}
              >
                禁用零产出
              </Button>
              <Button
                variant="outline"
                size="sm"
                onClick={() => void bulkDisable(["low_quality"])}
                disabled={saving || snapshotItems.length === 0}
              >
                禁用低质量
              </Button>
              <Button
                variant="outline"
                size="sm"
                onClick={() => void restoreAllDisabled()}
                disabled={saving || disabledSet.size === 0}
              >
                恢复全部禁用
              </Button>
          </FilterBar>
          {!live?.snapshot ? (
            <EmptyState
              title="当前任务还没有关键词引擎快照"
              description="关键词扫描启动后，引擎会按批次写入 keyword-engine.json；这里会自动出现并持续更新。"
            />
          ) : (
            <>
              <DataTable
                data={pageItems}
                columns={columns}
                className="max-h-[70vh]"
                empty={
                  <EmptyState
                    title="没有匹配的查询词"
                    description="调整搜索词或状态筛选后再试。"
                  />
                }
              />
              <Pagination
                page={page}
                pageSize={PAGE_SIZE}
                total={filtered.length}
                onPageChange={setPage}
              />
            </>
          )}
        </TabsContent>

        <TabsContent value="library" className="pt-4">
          {live?.catalog ? (
            <CatalogPanel
              catalog={live.catalog}
              disabledSet={disabledSet}
              onToggleGroup={toggleGroup}
            />
          ) : (
            <EmptyState
              title="词库尚未加载"
              description="刷新页面后重新读取内置词库。"
            />
          )}
        </TabsContent>

        <TabsContent value="customize" className="pt-4">
          <Card>
            <CardHeader>
              <CardTitle className="flex items-center gap-2 text-sm">
                <Sparkles className="size-4 text-primary" />
                参与关键词引擎
              </CardTitle>
              <CardDescription>
                自定义词会加入当前引擎；禁用词会从后续批次排除；数值参数控制探索、冷却和质量权重。
                {runActive
                  ? " 保存并勾选“应用到当前任务”后，运行中的引擎会在下一个批次热加载。"
                  : ""}
              </CardDescription>
            </CardHeader>
            <CardContent className="space-y-5">
              <div className="flex flex-wrap items-center gap-2">
                <Button variant="outline" size="sm" onClick={exportConfig}>
                  <Download className="size-4" />
                  导出配置
                </Button>
                <label className="inline-flex h-8 cursor-pointer items-center gap-1.5 rounded-md border px-3 text-sm transition-colors hover:bg-muted">
                  <Upload className="size-4" />
                  导入配置
                  <input
                    type="file"
                    accept="application/json,.json"
                    className="hidden"
                    onChange={(event) => {
                      const file = event.target.files?.[0];
                      if (file) void importConfig(file);
                      event.currentTarget.value = "";
                    }}
                  />
                </label>
                <span className="text-xs text-muted-foreground">
                  配置可在多台机器/多个任务之间复用。
                </span>
              </div>

              <div>
                <div className="mb-2 text-sm font-medium">一键策略</div>
                <div className="grid gap-2 sm:grid-cols-2 xl:grid-cols-4">
                  {strategyPresets.map((preset) => (
                    <button
                      key={preset.id}
                      type="button"
                      onClick={() => applyStrategy(preset)}
                      className={cn(
                        "rounded-xl border bg-card p-3 text-left transition-colors hover:bg-muted/50",
                        activeStrategy === preset.id &&
                          "border-primary bg-primary/5",
                      )}
                    >
                      <div className="text-sm font-medium">{preset.label}</div>
                      <div className="mt-1 text-xs text-muted-foreground">
                        {preset.description}
                      </div>
                    </button>
                  ))}
                </div>
              </div>

              <div>
                <div className="mb-2 text-sm font-medium">常用词包（一键加入）</div>
                <div className="flex flex-wrap gap-1.5">
                  {queryPacks.map((pack) => (
                    <Button
                      key={pack.label}
                      variant="outline"
                      size="sm"
                      onClick={() => addCustomQueries([...pack.queries])}
                    >
                      <Plus className="size-3.5" />
                      {pack.label}
                    </Button>
                  ))}
                </div>
              </div>

              <div className="grid gap-4 lg:grid-cols-2">
                <div className="space-y-2">
                  <Label>快速添加关键词</Label>
                  <div className="flex gap-2">
                    <Input
                      value={newQuery}
                      onChange={(event) => setNewQuery(event.target.value)}
                      onKeyDown={(event) => {
                        if (event.key === "Enter" && newQuery.trim()) {
                          event.preventDefault();
                          addCustomQueries([newQuery]);
                          setNewQuery("");
                        }
                      }}
                      placeholder="输入后回车，例如 deepseek 代理"
                    />
                    <Button
                      variant="secondary"
                      onClick={() => {
                        if (!newQuery.trim()) return;
                        addCustomQueries([newQuery]);
                        setNewQuery("");
                      }}
                    >
                      添加
                    </Button>
                  </div>
                  <div className="flex flex-wrap gap-1.5">
                    {customQueries.length ? (
                      customQueries.map((query) => (
                        <Badge
                          key={query}
                          variant="secondary"
                          className="gap-1 font-normal"
                        >
                          {query}
                          <button
                            type="button"
                            aria-label={`删除 ${query}`}
                            className="rounded-full text-muted-foreground hover:text-foreground"
                            onClick={() => removeCustomQuery(query)}
                          >
                            <X className="size-3" />
                          </button>
                        </Badge>
                      ))
                    ) : (
                      <span className="text-xs text-muted-foreground">
                        还没有自定义关键词；用上面的词包或输入框添加。
                      </span>
                    )}
                  </div>
                </div>

                <div className="space-y-2">
                  <Label>快速添加查询后缀</Label>
                  <div className="flex gap-2">
                    <Input
                      value={newSuffix}
                      onChange={(event) => setNewSuffix(event.target.value)}
                      onKeyDown={(event) => {
                        if (event.key === "Enter" && newSuffix.trim()) {
                          event.preventDefault();
                          addCustomSuffixes([newSuffix]);
                          setNewSuffix("");
                        }
                      }}
                      placeholder="例如 api、key、部署"
                    />
                    <Button
                      variant="secondary"
                      onClick={() => {
                        if (!newSuffix.trim()) return;
                        addCustomSuffixes([newSuffix]);
                        setNewSuffix("");
                      }}
                    >
                      添加
                    </Button>
                  </div>
                  <div className="flex flex-wrap gap-1.5">
                    {customSuffixes.length ? (
                      customSuffixes.map((suffix) => (
                        <Badge
                          key={suffix}
                          variant="secondary"
                          className="gap-1 font-normal"
                        >
                          {suffix.trim()}
                          <button
                            type="button"
                            aria-label={`删除后缀 ${suffix}`}
                            className="rounded-full text-muted-foreground hover:text-foreground"
                            onClick={() => removeCustomSuffix(suffix)}
                          >
                            <X className="size-3" />
                          </button>
                        </Badge>
                      ))
                    ) : (
                      <span className="text-xs text-muted-foreground">
                        还没有自定义后缀；内置后缀仍会自动参与变异。
                      </span>
                    )}
                  </div>
                </div>
              </div>

              {live?.catalog ? (
                <div>
                  <div className="mb-2 text-sm font-medium">按内置分类启用 / 禁用</div>
                  <div className="grid gap-2 sm:grid-cols-2">
                    {[
                      {
                        title: "硬厂商 / 产品词",
                        values: live.catalog.hard_providers,
                      },
                      {
                        title: "通用 AI 术语",
                        values: live.catalog.generic_terms,
                      },
                      {
                        title: "查询后缀词",
                        values: live.catalog.query_suffixes.filter(Boolean),
                      },
                      {
                        title: "兼容性 / 端点词",
                        values: live.catalog.compatibility_queries,
                      },
                    ].map((group) => {
                      const allDisabled = group.values.every((value) =>
                        disabledSet.has(value.toLowerCase()),
                      );
                      return (
                        <div
                          key={group.title}
                          className="flex items-center justify-between gap-3 rounded-lg border px-3 py-2"
                        >
                          <span className="text-sm">
                            {group.title}
                            <span className="ml-2 text-xs text-muted-foreground">
                              {group.values.length} 条
                            </span>
                          </span>
                          <Button
                            variant="ghost"
                            size="sm"
                            onClick={() =>
                              toggleGroup(group.values, !allDisabled)
                            }
                          >
                            {allDisabled ? "恢复本组" : "禁用本组"}
                          </Button>
                        </div>
                      );
                    })}
                  </div>
                </div>
              ) : null}

              <details className="rounded-xl border p-3">
                <summary className="cursor-pointer text-sm font-medium">
                  高级编辑：批量文本、数值策略、质量权重
                </summary>
              <div className="grid gap-4 lg:grid-cols-2">
                <div className="space-y-2">
                  <Label>自定义种子词（一行一个）</Label>
                  <Textarea
                    aria-label="自定义种子词（一行一个）"
                    rows={5}
                    value={draft.customQueriesText}
                    onChange={(event) =>
                      updateDraft({ customQueriesText: event.target.value })
                    }
                    placeholder={"ai api key\nclaude proxy\ndeepseek 部署"}
                  />
                  <p className="text-xs text-muted-foreground">
                    会作为高优先级查询加入下一次探索；已存在的词不会重复添加。
                  </p>
                </div>
                <div className="space-y-2">
                  <Label>自定义查询后缀（一行一个）</Label>
                  <Textarea
                    aria-label="自定义查询后缀（一行一个）"
                    rows={5}
                    value={draft.customSuffixesText}
                    onChange={(event) =>
                      updateDraft({ customSuffixesText: event.target.value })
                    }
                    placeholder={" api\n key\n 配置"}
                  />
                  <p className="text-xs text-muted-foreground">
                    引擎会把后缀追加到词根后；没有前导空格时会自动补一个空格。
                  </p>
                </div>
              </div>

              <div className="space-y-2">
                <Label>禁用查询词（一行一个）</Label>
                <Textarea
                  aria-label="禁用查询词（一行一个）"
                  rows={4}
                  value={draft.disabledQueriesText}
                  onChange={(event) =>
                    updateDraft({ disabledQueriesText: event.target.value })
                  }
                  placeholder={"不希望继续消耗 API 的查询词"}
                />
                <p className="text-xs text-muted-foreground">
                  禁用的词保留统计，但不会进入下一批查询；可在实时引擎表格里直接点击“禁用/启用”。
                </p>
              </div>

              <div className="grid gap-4 sm:grid-cols-2 xl:grid-cols-5">
                <NumberField
                  label="每批查询数"
                  value={draft.batchSize}
                  min={1}
                  onChange={(value) => updateDraft({ batchSize: value })}
                />
                <NumberField
                  label="探索比例"
                  value={draft.exploreRatio}
                  min={0}
                  max={1}
                  step={0.05}
                  onChange={(value) => updateDraft({ exploreRatio: value })}
                />
                <NumberField
                  label="零产出轮数"
                  value={draft.barrenRounds}
                  min={1}
                  onChange={(value) => updateDraft({ barrenRounds: value })}
                />
                <NumberField
                  label="低质量阈值"
                  value={draft.lowQualityRate}
                  min={0}
                  max={1}
                  step={0.01}
                  onChange={(value) => updateDraft({ lowQualityRate: value })}
                />
                <NumberField
                  label="冷却轮数"
                  value={draft.cooldownRounds}
                  min={1}
                  onChange={(value) => updateDraft({ cooldownRounds: value })}
                />
              </div>

              <div className="space-y-3 rounded-xl border bg-muted/10 p-3">
                <div className="flex flex-wrap items-center justify-between gap-3">
                  <div>
                    <div className="text-sm font-medium">自动补词</div>
                    <div className="text-xs text-muted-foreground">
                      词池耗尽或连续停滞时，从 Magpie、环境变量、host、模型、
                      兼容项目和仓库上下文补充新词。时间窗口扩展默认关闭，
                      开启后会改变“最近 N 天”的语义。
                    </div>
                  </div>
                  <div className="flex items-center gap-4">
                    <label className="flex items-center gap-2 text-xs">
                      启用
                      <Switch
                        checked={draft.autoReplenish}
                        onCheckedChange={(checked) =>
                          updateDraft({ autoReplenish: checked })
                        }
                      />
                    </label>
                    <label className="flex items-center gap-2 text-xs">
                      上下文挖词
                      <Switch
                        checked={draft.contextMining}
                        onCheckedChange={(checked) =>
                          updateDraft({ contextMining: checked })
                        }
                      />
                    </label>
                    <label className="flex items-center gap-2 text-xs">
                      扩大时间窗口
                      <Switch
                        checked={draft.windowWidening}
                        onCheckedChange={(checked) =>
                          updateDraft({ windowWidening: checked })
                        }
                      />
                    </label>
                  </div>
                </div>
                <div className="grid gap-4 sm:grid-cols-2 xl:grid-cols-3">
                  <NumberField
                    label="补词轮次"
                    value={draft.replenishRounds}
                    min={0}
                    onChange={(value) =>
                      updateDraft({ replenishRounds: value })
                    }
                  />
                  <NumberField
                    label="每轮补词数"
                    value={draft.replenishBatch}
                    min={1}
                    onChange={(value) =>
                      updateDraft({ replenishBatch: value })
                    }
                  />
                  <NumberField
                    label="词库上限"
                    value={draft.maxQueries}
                    min={1}
                    onChange={(value) => updateDraft({ maxQueries: value })}
                  />
                  <NumberField
                    label="停滞轮数"
                    value={draft.maxStalledRounds}
                    min={1}
                    onChange={(value) =>
                      updateDraft({ maxStalledRounds: value })
                    }
                  />
                  <NumberField
                    label="每次扩展天数"
                    value={draft.widenStepDays}
                    min={1}
                    onChange={(value) =>
                      updateDraft({ widenStepDays: value })
                    }
                  />
                  <NumberField
                    label="最大时间范围"
                    value={draft.maxSinceDays}
                    min={1}
                    onChange={(value) =>
                      updateDraft({ maxSinceDays: value })
                    }
                  />
                </div>
              </div>

              <div>
                <div className="mb-2 text-sm font-medium">质量权重</div>
                <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-5">
                  {Object.entries(draft.quality).map(([key, value]) => (
                    <div key={key} className="space-y-1.5">
                      <Label className="text-xs">
                        {qualityWeightLabels[key] ?? key}
                      </Label>
                      <Input
                        type="number"
                        step={0.05}
                        value={value}
                        onChange={(event) =>
                          updateDraft({
                            quality: {
                              ...draft.quality,
                              [key]: Number(event.target.value),
                            },
                          })
                        }
                      />
                    </div>
                  ))}
                </div>
              </div>
              </details>

              <label className="flex items-center justify-between gap-3 rounded-lg border bg-muted/20 px-3 py-2 text-sm">
                <span>
                  应用到当前任务并热加载
                  <span className="block text-xs text-muted-foreground">
                    写入当前 run 的 keyword-config.json；运行中的引擎下一批读取。
                  </span>
                </span>
                <Switch
                  checked={applyToRun}
                  onCheckedChange={setApplyToRun}
                />
              </label>

              <div className="flex flex-wrap items-center gap-2">
                <Button onClick={() => void saveConfig()} disabled={saving}>
                  {saving ? (
                    <Loader2 className="size-4 animate-spin" />
                  ) : (
                    <Save className="size-4" />
                  )}
                  保存关键词配置
                </Button>
                <Button
                  variant="outline"
                  onClick={resetDraft}
                  disabled={!configLoaded || saving}
                >
                  <Undo2 className="size-4" />
                  恢复当前生效值
                </Button>
                <Button
                  variant="ghost"
                  onClick={restoreBuiltin}
                  disabled={saving}
                >
                  填入内置默认策略
                </Button>
                {dirty ? (
                  <span className="text-xs text-amber-600 dark:text-amber-400">
                    有未保存修改
                  </span>
                ) : null}
              </div>
            </CardContent>
          </Card>
        </TabsContent>
      </Tabs>

      <Card>
        <CardHeader>
          <CardTitle className="text-sm">动态反馈说明</CardTitle>
          <CardDescription>
            关键词引擎在这些信号上持续调整下一批查询
          </CardDescription>
        </CardHeader>
        <CardContent className="grid gap-3 text-sm text-muted-foreground sm:grid-cols-2 xl:grid-cols-4">
          <InfoTile title="新增仓库" text="查询带来的新候选越多，质量分越高。" />
          <InfoTile title="存活 Key" text="通过假 Key 过滤的结果会提高权重。" />
          <InfoTile title="有效 / 高价值" text="面板独立验证层的结果会反馈到词库。" />
          <InfoTile title="用户参与" text="自定义词、禁用词和权重会进入下一批或下一次扫描。" />
        </CardContent>
      </Card>
    </div>
  );
}

function ActivityIcon() {
  return <TrendingUp className="size-4" />;
}

const qualityWeightLabels: Record<string, string> = {
  base: "基础分",
  survivor: "存活权重",
  valid: "有效权重",
  high_value: "高价值权重",
  no_valid_capability: "无有效能力因子",
};

function NumberField({
  label,
  value,
  min,
  max,
  step,
  onChange,
}: {
  label: string;
  value: number;
  min?: number;
  max?: number;
  step?: number;
  onChange: (value: number) => void;
}) {
  return (
    <div className="space-y-1.5">
      <Label className="text-xs">{label}</Label>
      <Input
        type="number"
        min={min}
        max={max}
        step={step}
        value={value}
        onChange={(event) => onChange(Number(event.target.value))}
      />
    </div>
  );
}

function InfoTile({ title, text }: { title: string; text: string }) {
  return (
    <div className="rounded-lg border p-3">
      <div className="font-medium text-foreground">{title}</div>
      <p className="mt-1">{text}</p>
    </div>
  );
}

function CatalogPanel({
  catalog,
  disabledSet,
  onToggleGroup,
}: {
  catalog: KeywordCatalog;
  disabledSet: Set<string>;
  onToggleGroup: (values: string[], disable: boolean) => void;
}) {
  return (
    <div className="space-y-4">
      <Card>
        <CardHeader>
          <CardTitle className="flex items-center gap-2 text-sm">
            <BookOpen className="size-4 text-primary" />
            引擎自带全量词库
          </CardTitle>
          <CardDescription>
            当前引擎启动时会加载 {catalog.seed_count} 个可执行种子查询；以下分类全部内置，可在扫描中继续变异。
          </CardDescription>
        </CardHeader>
        <CardContent className="grid gap-3 lg:grid-cols-2">
          <CatalogGroup
            title="硬厂商 / 产品词"
            description="直接指向 AI 厂商、模型或产品。"
            values={catalog.hard_providers}
            disabledSet={disabledSet}
            onToggleGroup={onToggleGroup}
          />
          <CatalogGroup
            title="通用 AI 术语"
            description="扩大 AI 项目、应用和工具型仓库覆盖。"
            values={catalog.generic_terms}
            disabledSet={disabledSet}
            onToggleGroup={onToggleGroup}
          />
          <CatalogGroup
            title="查询后缀"
            description="与词根组合成 api/key/env/部署等变体。"
            values={catalog.query_suffixes.filter(Boolean)}
            disabledSet={disabledSet}
            onToggleGroup={onToggleGroup}
          />
          <CatalogGroup
            title="兼容性 / 端点词"
            description="代理、中转、SDK 和常见环境变量名。"
            values={catalog.compatibility_queries}
            disabledSet={disabledSet}
            onToggleGroup={onToggleGroup}
          />
        </CardContent>
      </Card>
      <Card>
        <CardHeader>
          <CardTitle className="text-sm">文件名变异簇</CardTitle>
          <CardDescription>
            当查询里出现文件名关键词时，引擎会按这些扩展名族生成变体。
          </CardDescription>
        </CardHeader>
        <CardContent className="grid gap-3 sm:grid-cols-2 xl:grid-cols-3">
          {Object.entries(catalog.filename_clusters).map(([key, values]) => (
            <div key={key} className="rounded-lg border p-3">
              <div className="text-sm font-medium">{key}</div>
              <div className="mt-2 flex flex-wrap gap-1.5">
                {values.map((value) => (
                  <Badge key={value} variant="outline">
                    {value}
                  </Badge>
                ))}
              </div>
            </div>
          ))}
        </CardContent>
      </Card>
    </div>
  );
}

function CatalogGroup({
  title,
  description,
  values,
  disabledSet,
  onToggleGroup,
}: {
  title: string;
  description: string;
  values: string[];
  disabledSet: Set<string>;
  onToggleGroup: (values: string[], disable: boolean) => void;
}) {
  const allDisabled =
    values.length > 0 &&
    values.every((value) => disabledSet.has(value.toLowerCase()));
  return (
    <div className="rounded-xl border p-3">
      <div className="flex items-center justify-between gap-2">
        <div className="text-sm font-medium">{title}</div>
        <div className="flex items-center gap-2">
          <Badge variant="outline">{values.length}</Badge>
          <Button
            variant="ghost"
            size="sm"
            onClick={() => onToggleGroup(values, !allDisabled)}
          >
            {allDisabled ? "恢复本组" : "禁用本组"}
          </Button>
        </div>
      </div>
      <p className="mt-1 text-xs text-muted-foreground">{description}</p>
      <div className="mt-3 flex max-h-52 flex-wrap gap-1.5 overflow-auto">
        {values.map((value) => (
          <Badge key={value} variant="secondary" className="font-normal">
            {value}
          </Badge>
        ))}
      </div>
    </div>
  );
}
