"use client";

import {
  CalendarClock,
  CheckCircle2,
  History,
  KeyRound,
  Loader2,
  ScanSearch,
  Search,
  Settings2,
  ShieldCheck,
  SlidersHorizontal,
  Zap,
} from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import { toast } from "sonner";

import {
  scanParameterCatalog,
  scanParameterGroupLabels,
  type ScanParameterDefinition,
  type ScanParameterGroup,
} from "@/components/runs/scan-parameter-catalog";
import { Button } from "@/components/ui/button";
import { DateTimeRangePicker } from "@/components/ui/date-time-range";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { Textarea } from "@/components/ui/textarea";
import { api } from "@/lib/api";
import { discoveryModeLabels, formatDateTime, scanModeLabels } from "@/lib/labels";
import { cn } from "@/lib/utils";
import type { Run, ScanParams } from "@/lib/types";
import type { ScheduleData } from "@/lib/types";

type AdvancedState = Record<string, { enabled: boolean; value: string }>;
type PresetId = "safe" | "fast" | "deep";

const DAY_MS = 24 * 60 * 60 * 1000;

function rangeForDays(days: number) {
  const before = new Date();
  const after = new Date(before.getTime() - days * DAY_MS);
  return { after: after.toISOString(), before: before.toISOString() };
}

function defaultScanParams(): ScanParams {
  const range = rangeForDays(3650);
  return {
    scan_mode: "head",
    discovery_mode: "keyword",
    max_repos: 100,
    since_days: 3650,
    created_after: range.after,
    created_before: range.before,
    max_stars: 1_000_000,
    max_forks: 1_000_000,
    min_stars: 0,
    min_forks: 0,
    keyword_only: true,
    // 0.3.0 legacy fields kept for type/payload compatibility with historical
    // runs; discovery is keyword-only and the retired manual/range cursors are
    // no longer editable in this form.
    manual_only: false,
    range_top_id: 0,
    range_cursor: 0,
    range_bottom_id: 0,
    range_id_batch: 300,
    range_id_workers: 8,
    range_boundary_guard: 300,
    range_direction: "desc",
    range_catalog_db: "",
    repos: [],
    head_mode: "shallow",
    head_workers: 8,
    history_workers: 2,
    fetch_workers: 6,
    kingfisher_bin: "",
    coverage_db: "",
    skip_covered_head: true,
    rescan_updated: true,
    head_refresh: "on-push",
    history_refresh: "full",
    legacy_coverage: "verify",
    coverage_strict_sha: false,
    advanced_args: [],
  };
}

const groupOrder: ScanParameterGroup[] = [
  "discovery",
  "filter",
  "head",
  "history",
  "kingfisher",
  "fake",
  "http",
  "state",
];

const presets: {
  id: PresetId;
  label: string;
  description: string;
  icon: typeof ShieldCheck;
  apply: (current: ScanParams, advanced: AdvancedState) => {
    form: ScanParams;
    advanced: AdvancedState;
  };
}[] = [
  {
    id: "safe",
    label: "日常巡检",
    description: "近 7 天、低热度仓库，HEAD 扫描。",
    icon: ShieldCheck,
    apply: (current) => {
      const range = rangeForDays(7);
      return {
        form: {
          ...current,
          created_after: range.after,
          created_before: range.before,
          since_days: 7,
          scan_mode: "head",
          discovery_mode: "keyword",
          head_mode: "shallow",
          max_repos: 100,
          max_stars: 5,
          max_forks: 5,
          keyword_only: true,
          head_workers: 8,
          history_workers: 2,
          fetch_workers: 6,
        },
        advanced: {},
      };
    },
  },
  {
    id: "fast",
    label: "快速覆盖",
    description: "近 24 小时、高并发、API 扫描。",
    icon: Zap,
    apply: (current, advanced) => {
      const range = rangeForDays(1);
      return {
        form: {
          ...current,
          created_after: range.after,
          created_before: range.before,
          since_days: 1,
          scan_mode: "head",
          discovery_mode: "keyword",
          head_mode: "api",
          max_repos: 500,
          keyword_only: true,
          head_workers: 16,
          fetch_workers: 12,
        },
        advanced: {
          ...advanced,
          // `--head-mode api` 的 HEAD 扫描固定 250 个文件，预设不再写 12000。
          "--max-files": { enabled: true, value: "250" },
          "--max-file-bytes": { enabled: true, value: "1048576" },
          "--large-repo-mode": { enabled: true, value: "builtin" },
        },
      };
    },
  },
  {
    id: "deep",
    label: "历史深扫",
    description: "近 30 天、完整 Git 历史。",
    icon: History,
    apply: (current, advanced) => {
      const range = rangeForDays(30);
      return {
        form: {
          ...current,
          created_after: range.after,
          created_before: range.before,
          since_days: 30,
          scan_mode: "full-history",
          discovery_mode: "keyword",
          head_mode: "shallow",
          max_repos: 100,
          keyword_only: true,
          history_workers: 4,
          kingfisher_bin: current.kingfisher_bin,
        },
        advanced: {
          ...advanced,
          "--history-pages": { enabled: true, value: "10" },
          "--kingfisher-jobs": { enabled: true, value: "8" },
          "--kingfisher-timeout": { enabled: true, value: "300" },
        },
      };
    },
  },
];

function initialAdvancedState(): AdvancedState {
  return Object.fromEntries(
    scanParameterCatalog.map((item) => [
      item.flag,
      { enabled: false, value: item.defaultValue ?? "" },
    ]),
  );
}

export function RunForm({
  onCreated,
  mode = "run",
  onScheduled,
}: {
  onCreated?: (run: Run) => void;
  mode?: "run" | "schedule";
  onScheduled?: (schedule: ScheduleData) => void;
}) {
  const [form, setForm] = useState<ScanParams>(defaultScanParams);
  const [reposText, setReposText] = useState("");
  const [extraAdvancedText, setExtraAdvancedText] = useState("");
  const [advanced, setAdvanced] = useState<AdvancedState>(initialAdvancedState);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const [scheduleEnabled, setScheduleEnabled] = useState(true);
  const [scheduleMode, setScheduleMode] = useState<"interval" | "daily">(
    "interval",
  );
  const [scheduleInterval, setScheduleInterval] = useState(60);
  const [scheduleDailyTime, setScheduleDailyTime] = useState("03:00");
  const [activePreset, setActivePreset] = useState<PresetId | null>(null);
  const [advancedGroup, setAdvancedGroup] =
    useState<ScanParameterGroup>("discovery");
  const [advancedSearch, setAdvancedSearch] = useState("");

  useEffect(() => {
    let cancelled = false;
    (async () => {
      let next = defaultScanParams();
      try {
        const settings = await api.settings();
        next = {
          ...next,
          scan_mode: settings.default_scan_mode,
          max_repos: settings.default_max_repos,
          kingfisher_bin: settings.kingfisher_bin,
          head_workers: settings.head_workers,
          history_workers: settings.history_workers,
        };
      } catch (exc) {
        if (!cancelled) {
          toast.error(exc instanceof Error ? exc.message : "加载默认扫描参数失败");
        }
      }
      if (mode === "schedule") {
        try {
          const saved = await api.schedule();
          if (saved) {
            const params = saved.scan_params ?? {
              ...next,
              scan_mode: saved.scan_mode,
              max_repos: saved.max_repos,
              since_days: saved.since_days,
              max_stars: saved.max_stars,
              max_forks: saved.max_forks,
              min_stars: saved.min_stars,
              min_forks: saved.min_forks,
              keyword_only: saved.keyword_only,
              head_workers: saved.head_workers,
              history_workers: saved.history_workers,
              fetch_workers: saved.fetch_workers,
            };
            next = { ...next, ...params };
            setScheduleEnabled(saved.enabled);
            setScheduleMode(saved.mode);
            setScheduleInterval(saved.interval_minutes);
            setScheduleDailyTime(saved.daily_time);
          }
        } catch (exc) {
          if (!cancelled) {
            toast.error(exc instanceof Error ? exc.message : "加载定时扫描配置失败");
          }
        }
      }
      if (!cancelled) setForm(next);
    })();
    return () => {
      cancelled = true;
    };
  }, [mode]);

  function update<K extends keyof ScanParams>(key: K, value: ScanParams[K]) {
    setForm((current) => {
      const next = { ...current, [key]: value };
      if (key === "scan_mode" && value === "full-history") {
        next.head_mode = "shallow";
      }
      return next;
    });
    setActivePreset(null);
  }

  function updateDateRange(next: { after: string; before: string }) {
    const after = next.after ? new Date(next.after).getTime() : 0;
    const before = next.before ? new Date(next.before).getTime() : Date.now();
    const days =
      after && before > after
        ? Math.max(0, Math.ceil((before - after) / DAY_MS))
        : 7;
    setForm((current) => ({
      ...current,
      created_after: next.after,
      created_before: next.before,
      since_days: days,
    }));
    setActivePreset(null);
  }

  function updateAdvanced(
    flag: string,
    patch: Partial<{ enabled: boolean; value: string }>,
  ) {
    setAdvanced((current) => ({
      ...current,
      [flag]: { ...current[flag], ...patch },
    }));
    setActivePreset(null);
  }

  function applyPreset(preset: (typeof presets)[number]) {
    const result = preset.apply(form, advanced);
    setForm(result.form);
    setAdvanced(result.advanced);
    setActivePreset(preset.id);
    toast.success(`已应用“${preset.label}”预设`);
  }

  const generatedAdvancedArgs = useMemo(() => {
    const args: string[] = [];
    for (const item of scanParameterCatalog) {
      const state = advanced[item.flag];
      if (!state?.enabled) continue;
      if (item.type === "flag") {
        args.push(item.flag);
        continue;
      }
      const raw = state.value.trim();
      if (!raw) continue;
      if (item.repeatable) {
        for (const value of raw
          .split(/[\n,]/)
          .map((part) => part.trim())
          .filter(Boolean)) {
          args.push(item.flag, value);
        }
      } else {
        args.push(item.flag, raw);
      }
    }
    args.push(
      ...extraAdvancedText
        .split(/\r?\n/)
        .map((line) => line.trim())
        .filter(Boolean),
    );
    return args;
  }, [advanced, extraAdvancedText]);

  const enabledAdvancedCount = Object.values(advanced).filter(
    (item) => item.enabled,
  ).length;

  async function submit(event: React.FormEvent) {
    event.preventDefault();
    setError("");
    const repos = reposText
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter(Boolean);
    if (form.scan_mode === "full-history" && !form.kingfisher_bin) {
      setError("完整历史模式必须填写 Kingfisher 可执行文件路径。");
      return;
    }
    if (form.min_stars > form.max_stars) {
      setError("Star 范围下限不能大于上限。");
      return;
    }
    if (form.min_forks > form.max_forks) {
      setError("Fork 范围下限不能大于上限。");
      return;
    }
    if (
      advanced["--allow-fork"]?.enabled &&
      advanced["--only-fork"]?.enabled
    ) {
      setError("“允许 fork”与“只扫描 fork”不能同时启用。");
      return;
    }
    if (
      advanced["--history-max-commits"]?.enabled &&
      advanced["--history-since-commit"]?.enabled
    ) {
      setError("“最新提交数”与“历史起始提交”不能同时启用。");
      return;
    }
    if (
      form.scan_mode === "full-history" &&
      advanced["--no-history"]?.enabled
    ) {
      setError("完整历史模式不能启用“显式关闭历史”。");
      return;
    }
    setLoading(true);
    try {
      const scanParams = {
        ...form,
        repos,
        advanced_args: generatedAdvancedArgs,
      };
      if (mode === "schedule") {
        const saved = await api.updateSchedule({
          enabled: scheduleEnabled,
          mode: scheduleMode,
          interval_minutes: scheduleInterval,
          daily_time: scheduleDailyTime,
          scan_params: scanParams,
        });
        toast.success(
          scheduleEnabled ? "定时扫描已保存" : "定时扫描已保存但未启用",
        );
        onScheduled?.(saved);
      } else {
        const run = await api.startRun(scanParams);
        toast.success(`扫描任务 ${run.id.slice(0, 8)} 已启动`);
        onCreated?.(run);
      }
    } catch (exc) {
      const message =
        exc instanceof Error
          ? exc.message
          : mode === "schedule"
            ? "保存定时扫描失败"
            : "启动扫描失败";
      setError(message);
      toast.error(message);
    } finally {
      setLoading(false);
    }
  }

  return (
    <form className="space-y-5" onSubmit={submit}>
      {mode === "schedule" ? (
        <section className="rounded-xl border border-primary/30 bg-primary/5 p-4 shadow-sm">
          <div className="mb-3 flex items-center gap-2 text-sm font-semibold">
            <CalendarClock className="size-4 text-primary" />
            定时设置
          </div>
          <div className="grid gap-3 sm:grid-cols-3">
            <ToggleField
              label="启用定时扫描"
              checked={scheduleEnabled}
              onChange={setScheduleEnabled}
              testId="schedule-enabled"
            />
            <Field label="执行频率">
              <Select
                value={scheduleMode}
                onValueChange={(value) =>
                  setScheduleMode(value as "interval" | "daily")
                }
                items={[
                  { value: "interval", label: "按间隔" },
                  { value: "daily", label: "每天固定时间" },
                ]}
              >
                <SelectTrigger data-testid="schedule-mode">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="interval">按间隔</SelectItem>
                  <SelectItem value="daily">每天固定时间</SelectItem>
                </SelectContent>
              </Select>
            </Field>
            {scheduleMode === "interval" ? (
              <Field label="间隔（分钟）">
                <Input
                  data-testid="schedule-interval"
                  type="number"
                  min={1}
                  value={scheduleInterval}
                  onChange={(event) =>
                    setScheduleInterval(Number(event.target.value))
                  }
                />
              </Field>
            ) : (
              <Field label="每天时间">
                <Input
                  data-testid="schedule-daily-time"
                  type="time"
                  value={scheduleDailyTime}
                  onChange={(event) => setScheduleDailyTime(event.target.value)}
                />
              </Field>
            )}
          </div>
          <p className="mt-2 text-[11px] leading-4 text-muted-foreground">
            保存后会按这里的频率自动创建任务；扫描参数与手动任务完全一致。
          </p>
        </section>
      ) : null}
      <div className="grid gap-2 sm:grid-cols-3">
        {presets.map((preset) => {
          const Icon = preset.icon;
          return (
            <button
              key={preset.id}
              type="button"
              data-testid={`scan-preset-${preset.id}`}
              onClick={() => applyPreset(preset)}
              className={cn(
                "group rounded-xl border bg-card p-3 text-left transition-colors hover:border-primary/40 hover:bg-primary/5",
                activePreset === preset.id && "border-primary bg-primary/5",
              )}
            >
              <div className="flex items-center gap-2 text-sm font-medium">
                <Icon className="size-4 text-primary" />
                {preset.label}
              </div>
              <p className="mt-1 text-xs leading-5 text-muted-foreground">
                {preset.description}
              </p>
            </button>
          );
        })}
      </div>

      <Tabs defaultValue="basic">
        <TabsList variant="line" className="w-full justify-start border-b pb-2">
          <TabsTrigger value="basic" data-testid="scan-tab-basic">
            <Settings2 className="size-4" />
            配置任务
          </TabsTrigger>
          <TabsTrigger value="advanced" data-testid="scan-tab-advanced">
            <SlidersHorizontal className="size-4" />
            专家参数
            {enabledAdvancedCount > 0 ? (
              <span className="rounded-full bg-primary px-1.5 text-[10px] text-primary-foreground">
                {enabledAdvancedCount}
              </span>
            ) : null}
          </TabsTrigger>
        </TabsList>

        <TabsContent value="basic" className="pt-4">
          <div className="grid gap-5 xl:grid-cols-[minmax(0,1fr)_300px]">
            <div className="space-y-4 pb-24">
              <FormSection
                number="01"
                title="选择扫描目标"
                description="先决定扫描内容，再配置 HEAD 扫描方式。"
              >
                <div className="grid gap-3 sm:grid-cols-2">
                  <Field label="扫描模式" hint="HEAD 只扫当前版本；完整历史会扫描 Git 全部提交。">
                    <Select
                      value={form.scan_mode}
                      onValueChange={(value) =>
                        update("scan_mode", value as ScanParams["scan_mode"])
                      }
                      items={[
                        { value: "head", label: "仅当前版本（HEAD）" },
                        { value: "full-history", label: "完整 Git 历史" },
                      ]}
                    >
                      <SelectTrigger
                        className="w-full"
                        data-testid="scan-mode-trigger"
                        aria-label="扫描模式"
                      >
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value="head">仅当前版本（HEAD）</SelectItem>
                        <SelectItem value="full-history">完整 Git 历史</SelectItem>
                      </SelectContent>
                    </Select>
                  </Field>
                </div>
                <div className="grid gap-3 sm:grid-cols-2">
                  <Field
                    label="HEAD 扫描方式"
                    hint="API 模式更快；完整历史固定使用 Kingfisher。"
                  >
                    <Select
                      value={form.head_mode}
                      onValueChange={(value) =>
                        update("head_mode", value as ScanParams["head_mode"])
                      }
                      disabled={form.scan_mode === "full-history"}
                      items={[
                        { value: "shallow", label: "浅克隆 + Kingfisher" },
                        { value: "api", label: "Gitee API（更快）" },
                      ]}
                    >
                      <SelectTrigger
                        className="w-full"
                        data-testid="head-mode-trigger"
                        aria-label="HEAD 扫描方式"
                      >
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value="shallow">浅克隆 + Kingfisher</SelectItem>
                        <SelectItem value="api">Gitee API（更快）</SelectItem>
                      </SelectContent>
                    </Select>
                  </Field>
                  <NumberField
                    label="最多扫描仓库数"
                    hint="达到目标后停止入队；不代表失败数。"
                    testId="max-repos"
                    value={form.max_repos}
                    min={1}
                    onChange={(value) => update("max_repos", value)}
                  />
                </div>
                <div className="flex flex-wrap items-center gap-3 rounded-xl border bg-muted/20 px-3 py-2.5">
                  <ToggleField
                    label="强制关键词发现"
                    checked={form.keyword_only}
                    onChange={(value) => {
                      setForm((current) => ({
                        ...current,
                        keyword_only: value,
                        discovery_mode: value ? "keyword" : "auto",
                      }));
                      setActivePreset(null);
                    }}
                    testId="keyword-only-switch"
                  />
                  <span className="text-xs text-muted-foreground">
                    关键词检索是唯一发现通道，不会混入随机 ID 探测。
                  </span>
                </div>
              </FormSection>

              <FormSection
                number="02"
                title="限定仓库范围"
                description="时间按仓库创建时间过滤，不是按最后更新时间。"
              >
                <DateTimeRangePicker
                  after={form.created_after}
                  before={form.created_before}
                  onChange={updateDateRange}
                />
                <div className="grid gap-3 sm:grid-cols-2">
                  <RangeField
                    label="Star 数量"
                    hint="默认 0–1000000；只按低热度过滤会漏掉真实 AI 项目。"
                    minValue={form.min_stars}
                    maxValue={form.max_stars}
                    onMinChange={(value) => update("min_stars", value)}
                    onMaxChange={(value) => update("max_stars", value)}
                    testId="star-range"
                  />
                  <RangeField
                    label="Fork 数量"
                    hint="默认 0–1000000；与 Star 一起过滤。"
                    minValue={form.min_forks}
                    maxValue={form.max_forks}
                    onMinChange={(value) => update("min_forks", value)}
                    onMaxChange={(value) => update("max_forks", value)}
                    testId="fork-range"
                  />
                </div>
              </FormSection>

              <FormSection
                number="03"
                title="执行与复扫"
                description="控制扫描并发、覆盖跳过和仓库更新后的复扫策略。"
              >
                <div className="grid gap-3 sm:grid-cols-3">
                  <NumberField
                    label="HEAD 并发"
                    hint="仅 HEAD 模式生效。"
                    value={form.head_workers}
                    min={1}
                    onChange={(value) => update("head_workers", value)}
                  />
                  <NumberField
                    label="历史并发"
                    hint="仅完整历史模式生效。"
                    value={form.history_workers}
                    min={1}
                    onChange={(value) => update("history_workers", value)}
                  />
                  <NumberField
                    label="API 拉取并发"
                    hint="HEAD API 模式的并发。"
                    value={form.fetch_workers}
                    min={1}
                    onChange={(value) => update("fetch_workers", value)}
                  />
                </div>
                <div className="grid gap-2 rounded-xl border bg-muted/20 p-3 sm:grid-cols-3">
                  <ToggleField
                    label="已覆盖 HEAD 跳过"
                    checked={form.skip_covered_head}
                    onChange={(value) => update("skip_covered_head", value)}
                    testId="skip-covered-head-switch"
                  />
                  <ToggleField
                    label="仓库更新后复扫"
                    checked={form.rescan_updated}
                    onChange={(value) => update("rescan_updated", value)}
                    testId="rescan-updated-switch"
                  />
                  <ToggleField
                    label="严格 SHA 校验"
                    checked={form.coverage_strict_sha}
                    onChange={(value) => update("coverage_strict_sha", value)}
                    testId="coverage-strict-sha-switch"
                  />
                </div>
                <div className="grid gap-3 sm:grid-cols-2">
                  <Field label="HEAD 刷新策略">
                    <Select
                      value={form.head_refresh}
                      onValueChange={(value) =>
                        update(
                          "head_refresh",
                          value as ScanParams["head_refresh"],
                        )
                      }
                      items={[
                        { value: "off", label: "关闭" },
                        { value: "on-push", label: "推送后复扫" },
                        { value: "always", label: "总是复扫" },
                      ]}
                    >
                      <SelectTrigger className="w-full" aria-label="HEAD 刷新策略">
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value="off">关闭</SelectItem>
                        <SelectItem value="on-push">推送后复扫</SelectItem>
                        <SelectItem value="always">总是复扫</SelectItem>
                      </SelectContent>
                    </Select>
                  </Field>
                  <Field label="全历史刷新策略">
                    <Select
                      value={form.history_refresh}
                      onValueChange={(value) =>
                        update(
                          "history_refresh",
                          value as ScanParams["history_refresh"],
                        )
                      }
                      items={[
                        { value: "off", label: "关闭" },
                        { value: "full", label: "更新后全量重扫" },
                        { value: "incremental", label: "更新后增量扫" },
                      ]}
                    >
                      <SelectTrigger className="w-full" aria-label="全历史刷新策略">
                        <SelectValue />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value="off">关闭</SelectItem>
                        <SelectItem value="full">更新后全量重扫</SelectItem>
                        <SelectItem value="incremental">更新后增量扫</SelectItem>
                      </SelectContent>
                    </Select>
                  </Field>
                </div>
                <Field
                  label="Kingfisher 可执行文件"
                  hint="完整历史模式必需；设置页会自动填入当前有效路径。"
                >
                  <Input
                    data-testid="kingfisher-bin"
                    value={form.kingfisher_bin}
                    onChange={(event) =>
                      update("kingfisher_bin", event.target.value)
                    }
                    placeholder="/opt/kingfisher/kingfisher"
                  />
                </Field>
              </FormSection>

              <FormSection
                number="04"
                title="手工仓库（可选）"
                description="作为显式扫描输入；每行一个 owner/repo 或 Gitee URL。"
              >
                <Textarea
                  data-testid="manual-repos"
                  value={reposText}
                  onChange={(event) => setReposText(event.target.value)}
                  placeholder={"owner/repo\nhttps://gitee.com/owner/repo.git"}
                  rows={4}
                />
              </FormSection>
            </div>

            <aside className="space-y-3 xl:sticky xl:top-24 xl:self-start">
              <TaskSummary form={form} />
              <div className="rounded-xl border bg-card p-3">
                <div className="flex items-center gap-2 text-xs font-medium text-muted-foreground">
                  <KeyRound className="size-3.5 text-primary" />
                  独立验证层已启用
                </div>
                <p className="mt-1 text-xs leading-5 text-muted-foreground">
                  扫描出现存活 Key 后会立即进入额度/有效性验证，不会阻塞发现和扫描线程。
                </p>
              </div>
              <p className="text-center text-[11px] leading-4 text-muted-foreground">
                启动前会再次校验范围和模式；任务可随时停止并从状态库续跑。
              </p>
            </aside>
          </div>
        </TabsContent>

        <TabsContent value="advanced" className="space-y-3 pt-4">
          <div className="rounded-xl border bg-muted/20 p-3 text-sm">
            <div className="flex items-center gap-2 font-medium">
              <SlidersHorizontal className="size-4 text-primary" />
              专家模式
            </div>
            <p className="mt-1 text-xs leading-5 text-muted-foreground">
              这里覆盖完整参数目录。未启用的参数使用 CLI 默认值；不建议首次使用时修改。
            </p>
          </div>
          <div className="relative">
            <Search className="pointer-events-none absolute left-2.5 top-1/2 size-4 -translate-y-1/2 text-muted-foreground" />
            <Input
              className="pl-8"
              value={advancedSearch}
              onChange={(event) => setAdvancedSearch(event.target.value)}
              placeholder="搜索参数名、CLI flag 或说明…"
              data-testid="advanced-search"
            />
          </div>
          {advancedSearch.trim() ? (
            <div className="grid gap-3 sm:grid-cols-2">
              {scanParameterCatalog
                .filter((item) => item.group !== "validation")
                .filter((item) =>
                  `${item.label} ${item.flag} ${item.description}`
                    .toLowerCase()
                    .includes(advancedSearch.trim().toLowerCase()),
                )
                .map((item) => (
                  <AdvancedField
                    key={item.flag}
                    item={item}
                    state={advanced[item.flag] ?? { enabled: false, value: "" }}
                    onChange={updateAdvanced}
                  />
                ))}
            </div>
          ) : (
            <>
              <div className="flex flex-wrap gap-1.5">
                {groupOrder.map((group) => (
                  <button
                    key={group}
                    type="button"
                    onClick={() => setAdvancedGroup(group)}
                    data-testid={`advanced-group-${group}`}
                    className={cn(
                      "rounded-full border px-3 py-1.5 text-xs transition-colors",
                      advancedGroup === group
                        ? "border-primary bg-primary/10 text-primary"
                        : "hover:bg-muted",
                    )}
                  >
                    {scanParameterGroupLabels[group]}
                  </button>
                ))}
              </div>
              <AdvancedGroup
                group={advancedGroup}
                advanced={advanced}
                onChange={updateAdvanced}
              />
            </>
          )}
          <Field
            label="额外高级参数"
            hint="每行一个 token；仅用于参数目录未覆盖的合法 CLI 参数。"
          >
            <Textarea
              value={extraAdvancedText}
              onChange={(event) => setExtraAdvancedText(event.target.value)}
              rows={3}
              placeholder={"--max-errors\n50"}
            />
          </Field>
          <div className="rounded-xl border bg-muted/30 p-3">
            <div className="mb-2 flex items-center justify-between text-xs">
              <span className="font-medium">将追加的高级参数</span>
              <span className="text-muted-foreground">
                {generatedAdvancedArgs.length} 个 token
              </span>
            </div>
            <pre className="max-h-36 overflow-auto whitespace-pre-wrap break-all font-mono text-[11px] text-muted-foreground">
              {generatedAdvancedArgs.length
                ? generatedAdvancedArgs.join(" ")
                : "（使用默认值）"}
            </pre>
          </div>
        </TabsContent>
      </Tabs>

      <div className="sticky bottom-0 z-20 -mx-1 border-t bg-popover/95 px-1 py-3 backdrop-blur">
        <div className="space-y-2">
          {error ? (
            <div className="rounded-xl border border-destructive/30 bg-destructive/10 px-3 py-2 text-sm text-destructive">
              {error}
            </div>
          ) : null}
          <Button
            type="submit"
            className="w-full"
            size="lg"
            disabled={loading}
            data-testid={mode === "schedule" ? "save-schedule-scan" : "start-scan"}
          >
            {loading ? (
              <Loader2 className="size-4 animate-spin" />
            ) : mode === "schedule" ? (
              <CalendarClock className="size-4" />
            ) : (
              <ScanSearch className="size-4" />
            )}
            {loading
              ? mode === "schedule"
                ? "正在保存…"
                : "正在启动…"
              : mode === "schedule"
                ? "保存定时扫描"
                : "启动扫描"}
          </Button>
        </div>
      </div>
    </form>
  );
}

function TaskSummary({ form }: { form: ScanParams }) {
  return (
    <div className="rounded-xl border bg-card p-4 shadow-sm">
      <div className="flex items-center gap-2 text-sm font-semibold">
        <CheckCircle2 className="size-4 text-primary" />
        任务摘要
      </div>
      <div className="mt-3 space-y-2 text-xs">
        <SummaryRow
          label="扫描"
          value={scanModeLabels[form.scan_mode] ?? form.scan_mode}
        />
        <SummaryRow
          label="发现"
          value={discoveryModeLabels[form.discovery_mode] ?? form.discovery_mode}
        />
        <SummaryRow
          label="时间"
          value={`${formatDateTime(form.created_after)} → ${formatDateTime(
            form.created_before,
          )}`}
        />
        <SummaryRow
          label="热度"
          value={`Star ${form.min_stars}–${form.max_stars} · Fork ${form.min_forks}–${form.max_forks}`}
        />
        <SummaryRow label="目标" value={`${form.max_repos} 个仓库`} />
      </div>
    </div>
  );
}

function SummaryRow({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex items-start justify-between gap-3">
      <span className="shrink-0 text-muted-foreground">{label}</span>
      <span className="text-right font-medium">{value}</span>
    </div>
  );
}

function FormSection({
  number,
  title,
  description,
  children,
}: {
  number: string;
  title: string;
  description: string;
  children: React.ReactNode;
}) {
  return (
    <section className="rounded-xl border bg-card p-4 shadow-sm sm:p-5">
      <div className="mb-4 flex items-start gap-3">
        <span className="flex size-7 shrink-0 items-center justify-center rounded-full border bg-muted text-[11px] font-semibold text-muted-foreground">
          {number}
        </span>
        <div>
          <h2 className="text-sm font-semibold">{title}</h2>
          <p className="mt-0.5 text-xs text-muted-foreground">{description}</p>
        </div>
      </div>
      <div className="space-y-3">{children}</div>
    </section>
  );
}

function Field({
  label,
  hint,
  children,
}: {
  label: string;
  hint?: string;
  children: React.ReactNode;
}) {
  return (
    <div className="space-y-1.5">
      <Label>{label}</Label>
      {children}
      {hint ? (
        <p className="text-[11px] leading-4 text-muted-foreground">{hint}</p>
      ) : null}
    </div>
  );
}

function NumberField({
  label,
  hint,
  value,
  min = 0,
  testId,
  onChange,
}: {
  label: string;
  hint?: string;
  value: number;
  min?: number;
  testId?: string;
  onChange: (value: number) => void;
}) {
  return (
    <Field label={label} hint={hint}>
      <Input
        data-testid={testId}
        type="number"
        min={min}
        value={value}
        onChange={(event) => onChange(Number(event.target.value))}
      />
    </Field>
  );
}

function RangeField({
  label,
  hint,
  minValue,
  maxValue,
  onMinChange,
  onMaxChange,
  testId,
}: {
  label: string;
  hint?: string;
  minValue: number;
  maxValue: number;
  onMinChange: (value: number) => void;
  onMaxChange: (value: number) => void;
  testId: string;
}) {
  return (
    <Field label={label} hint={hint}>
      <div className="flex items-center gap-2" data-testid={testId}>
        <Input
          aria-label={`${label}下限`}
          type="number"
          min={0}
          value={minValue}
          onChange={(event) => onMinChange(Number(event.target.value))}
          className="text-center"
        />
        <span className="text-xs text-muted-foreground">至</span>
        <Input
          aria-label={`${label}上限`}
          type="number"
          min={0}
          value={maxValue}
          onChange={(event) => onMaxChange(Number(event.target.value))}
          className="text-center"
        />
      </div>
    </Field>
  );
}

function ToggleField({
  label,
  checked,
  onChange,
  testId,
}: {
  label: string;
  checked: boolean;
  onChange: (value: boolean) => void;
  testId?: string;
}) {
  return (
    <label
      className="flex items-center justify-between gap-2 rounded-lg border bg-card px-3 py-2 text-sm"
      data-testid={testId}
    >
      {label}
      <Switch
        data-testid={testId ? `${testId}-control` : undefined}
        checked={checked}
        onCheckedChange={onChange}
      />
    </label>
  );
}

function AdvancedGroup({
  group,
  advanced,
  onChange,
}: {
  group: ScanParameterGroup;
  advanced: AdvancedState;
  onChange: (
    flag: string,
    patch: Partial<{ enabled: boolean; value: string }>,
  ) => void;
}) {
  const items = scanParameterCatalog.filter((item) => item.group === group);
  return (
    <div className="rounded-xl border bg-card p-3">
      <div className="mb-3 flex items-center justify-between text-sm font-medium">
        <span>{scanParameterGroupLabels[group]}</span>
        <span className="text-xs font-normal text-muted-foreground">
          已启用{" "}
          {items.filter((item) => advanced[item.flag]?.enabled).length} /{" "}
          {items.length}
        </span>
      </div>
      <div className="grid gap-3 sm:grid-cols-2">
        {items.map((item) => (
          <AdvancedField
            key={item.flag}
            item={item}
            state={advanced[item.flag] ?? { enabled: false, value: "" }}
            onChange={onChange}
          />
        ))}
      </div>
    </div>
  );
}

function AdvancedField({
  item,
  state,
  onChange,
}: {
  item: ScanParameterDefinition;
  state: { enabled: boolean; value: string };
  onChange: (
    flag: string,
    patch: Partial<{ enabled: boolean; value: string }>,
  ) => void;
}) {
  return (
    <div
      className="rounded-lg border bg-background/60 p-2.5"
      data-testid={`advanced-${item.flag.slice(2)}`}
    >
      <label className="flex items-start justify-between gap-3">
        <div className="min-w-0">
          <div className="text-sm font-medium">{item.label}</div>
          <div className="mt-0.5 text-[11px] leading-4 text-muted-foreground">
            {item.description}
            <span className="ml-1 font-mono opacity-80">{item.flag}</span>
          </div>
        </div>
        <Switch
          data-testid={`advanced-${item.flag.slice(2)}-switch`}
          checked={state.enabled}
          onCheckedChange={(enabled) =>
            onChange(item.flag, {
              enabled,
              value: state.value || item.defaultValue || "",
            })
          }
        />
      </label>
      {item.type !== "flag" ? (
        <div className="mt-2">
          {item.type === "select" && item.options ? (
            <Select
              value={state.value || item.defaultValue || item.options[0]?.value}
              onValueChange={(value) => {
                if (value) onChange(item.flag, { value, enabled: true });
              }}
              disabled={!state.enabled}
              items={item.options}
            >
              <SelectTrigger className="w-full" size="sm">
                <SelectValue />
              </SelectTrigger>
              <SelectContent>
                {item.options.map((option) => (
                  <SelectItem key={option.value} value={option.value}>
                    {option.label}
                  </SelectItem>
                ))}
              </SelectContent>
            </Select>
          ) : (
            <Input
              data-testid={`advanced-${item.flag.slice(2)}-value`}
              type={item.type === "number" ? "number" : "text"}
              value={state.value}
              onChange={(event) =>
                onChange(item.flag, { value: event.target.value, enabled: true })
              }
              disabled={!state.enabled}
              placeholder={item.placeholder ?? item.defaultValue ?? ""}
            />
          )}
          {item.defaultValue ? (
            <div className="mt-1 text-[10px] text-muted-foreground">
              CLI 默认：{item.defaultValue}
            </div>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}
