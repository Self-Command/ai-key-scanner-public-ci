"use client";

import {
  CalendarClock,
  Check,
  Database,
  HardDrive,
  KeyRound,
  Loader2,
  Monitor,
  Moon,
  Palette,
  Play,
  RefreshCw,
  Save,
  ShieldCheck,
  Server,
  Sun,
  Trash2,
} from "lucide-react";
import { useTheme } from "next-themes";
import { useEffect, useState } from "react";
import { toast } from "sonner";

import {
  paletteOptions,
  usePalette,
  type PaletteId,
} from "@/components/theme-provider";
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
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from "@/components/ui/select";
import { Switch } from "@/components/ui/switch";
import {
  ConfirmDialog,
  CopyButton,
  ErrorState,
  LoadingState,
  PageHeader,
} from "@/components/ui-kit";
import { api } from "@/lib/api";
import { formatDateTime } from "@/lib/labels";
import type {
  RevalidationData,
  ScheduleData,
  SettingsData,
  SystemInfo,
} from "@/lib/types";
import { cn } from "@/lib/utils";

const themeModes = [
  { id: "light", label: "浅色", icon: Sun },
  { id: "dark", label: "深色", icon: Moon },
  { id: "system", label: "跟随系统", icon: Monitor },
] as const;

export default function SettingsPage() {
  const { theme, setTheme } = useTheme();
  const { palette, setPalette } = usePalette();
  const [settings, setSettings] = useState<SettingsData | null>(null);
  const [systemInfo, setSystemInfo] = useState<SystemInfo | null>(null);
  const [schedule, setSchedule] = useState<ScheduleData | null>(null);
  const [revalidation, setRevalidation] = useState<RevalidationData | null>(
    null,
  );
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState("");
  const [token, setToken] = useState("");
  const [kingfisher, setKingfisher] = useState("");
  const [maxRepos, setMaxRepos] = useState(100);
  const [scanMode, setScanMode] = useState<"head" | "full-history">("head");
  const [headWorkers, setHeadWorkers] = useState(4);
  const [historyWorkers, setHistoryWorkers] = useState(2);
  const [validationTimeout, setValidationTimeout] = useState(6);
  const [manualValidationTimeout, setManualValidationTimeout] = useState(30);
  const [validationConcurrency, setValidationConcurrency] = useState(8);
  const [validationMinimal, setValidationMinimal] = useState(true);
  const [scheduleEnabled, setScheduleEnabled] = useState(false);
  const [scheduleMode, setScheduleMode] = useState<"interval" | "daily">(
    "interval",
  );
  const [scheduleInterval, setScheduleInterval] = useState(60);
  const [scheduleDailyTime, setScheduleDailyTime] = useState("03:00");
  const [scheduleScanMode, setScheduleScanMode] = useState<
    "head" | "full-history"
  >("head");
  const [scheduleMaxRepos, setScheduleMaxRepos] = useState(100);
  const [scheduleSinceDays, setScheduleSinceDays] = useState(7);
  const [scheduleMaxStars, setScheduleMaxStars] = useState(5);
  const [scheduleMaxForks, setScheduleMaxForks] = useState(5);
  const [scheduleMinStars, setScheduleMinStars] = useState(0);
  const [scheduleMinForks, setScheduleMinForks] = useState(0);
  const [scheduleKeywordOnly, setScheduleKeywordOnly] = useState(true);
  const [revalidationEnabled, setRevalidationEnabled] = useState(false);
  const [revalidationInterval, setRevalidationInterval] = useState(24);
  const [revalidationScope, setRevalidationScope] = useState<
    "valid" | "quota_negative" | "all"
  >("valid");
  const [revalidationBudget, setRevalidationBudget] = useState(200);
  const [revalidationConcurrency, setRevalidationConcurrency] = useState(4);
  const [revalidationTimeout, setRevalidationTimeout] = useState(8);
  const [revalidationZeroInterval, setRevalidationZeroInterval] = useState(168);
  const [currentPassword, setCurrentPassword] = useState("");
  const [newPassword, setNewPassword] = useState("");
  const [passwordSaving, setPasswordSaving] = useState(false);
  const [clearTokenOpen, setClearTokenOpen] = useState(false);

  function applySettings(data: SettingsData) {
    setSettings(data);
    setKingfisher(data.kingfisher_bin);
    setMaxRepos(data.default_max_repos);
    setScanMode(data.default_scan_mode);
    setHeadWorkers(data.head_workers);
    setHistoryWorkers(data.history_workers);
    setValidationTimeout(data.validation_timeout ?? 6);
    setManualValidationTimeout(data.manual_validation_timeout ?? 30);
    setValidationConcurrency(data.validation_concurrency ?? 8);
    setValidationMinimal(data.validation_minimal ?? true);
  }

  function applySchedule(data: ScheduleData) {
    setSchedule(data);
    setScheduleEnabled(data.enabled);
    setScheduleMode(data.mode);
    setScheduleInterval(data.interval_minutes);
    setScheduleDailyTime(data.daily_time);
    setScheduleScanMode(data.scan_mode);
    setScheduleMaxRepos(data.max_repos);
    setScheduleSinceDays(data.since_days);
    setScheduleMaxStars(data.max_stars);
    setScheduleMaxForks(data.max_forks);
    setScheduleMinStars(data.min_stars);
    setScheduleMinForks(data.min_forks);
    setScheduleKeywordOnly(data.keyword_only);
  }

  function applyRevalidation(data: RevalidationData) {
    setRevalidation(data);
    setRevalidationEnabled(data.enabled);
    setRevalidationInterval(data.interval_hours);
    setRevalidationScope(data.scope);
    setRevalidationBudget(data.budget_per_day);
    setRevalidationConcurrency(data.concurrency);
    setRevalidationTimeout(data.timeout);
    setRevalidationZeroInterval(data.zero_interval_hours);
  }

  function load() {
    setLoading(true);
    setError("");
    Promise.all([
      api.settings(),
      api.systemInfo().catch(() => null),
      api.schedule().catch(() => null),
      api.revalidation().catch(() => null),
    ])
      .then(([data, info, scheduleData, revalidationData]) => {
        applySettings(data);
        setSystemInfo(info);
        if (scheduleData) applySchedule(scheduleData);
        if (revalidationData) applyRevalidation(revalidationData);
      })
      .catch((exc) => setError(exc instanceof Error ? exc.message : "设置加载失败"))
      .finally(() => setLoading(false));
  }

  useEffect(load, []);

  async function save() {
    setSaving(true);
    try {
      const payload: Record<string, unknown> = {
        default_max_repos: maxRepos,
        default_scan_mode: scanMode,
        kingfisher_bin: kingfisher,
        head_workers: headWorkers,
        history_workers: historyWorkers,
        validation_timeout: validationTimeout,
        manual_validation_timeout: manualValidationTimeout,
        validation_concurrency: validationConcurrency,
        validation_minimal: validationMinimal,
      };
      if (token.trim()) payload.gitee_token = token.trim();
      const updated = await api.updateSettings(payload);
      applySettings(updated);
      setToken("");
      toast.success("设置已保存");
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "设置保存失败");
    } finally {
      setSaving(false);
    }
  }

  async function clearToken() {
    setSaving(true);
    try {
      const updated = await api.updateSettings({ gitee_token: "" });
      applySettings(updated);
      toast.success("Gitee Token 已清除");
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "Token 清除失败");
    } finally {
      setSaving(false);
    }
  }

  async function saveSchedule() {
    setSaving(true);
    try {
      const scanParams = schedule?.scan_params
        ? {
            ...schedule.scan_params,
            scan_mode: scheduleScanMode,
            max_repos: scheduleMaxRepos,
            since_days: scheduleSinceDays,
            max_stars: scheduleMaxStars,
            max_forks: scheduleMaxForks,
            min_stars: scheduleMinStars,
            min_forks: scheduleMinForks,
            keyword_only: scheduleKeywordOnly,
          }
        : undefined;
      const updated = await api.updateSchedule({
        enabled: scheduleEnabled,
        mode: scheduleMode,
        interval_minutes: scheduleInterval,
        daily_time: scheduleDailyTime,
        scan_mode: scheduleScanMode,
        max_repos: scheduleMaxRepos,
        since_days: scheduleSinceDays,
        max_stars: scheduleMaxStars,
        max_forks: scheduleMaxForks,
        min_stars: scheduleMinStars,
        min_forks: scheduleMinForks,
        keyword_only: scheduleKeywordOnly,
        scan_params: scanParams,
      });
      applySchedule(updated);
      toast.success("定时扫描设置已保存");
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "定时扫描保存失败");
    } finally {
      setSaving(false);
    }
  }

  async function runScheduleNow() {
    setSaving(true);
    try {
      const result = await api.runScheduleNow();
      if (result.schedule) applySchedule(result.schedule);
      toast.success(
        result.run
          ? `已启动扫描 ${result.run.id.slice(0, 8)}`
          : "已触发定时扫描",
      );
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "立即运行失败");
    } finally {
      setSaving(false);
    }
  }

  async function saveRevalidation() {
    setSaving(true);
    try {
      const updated = await api.updateRevalidation({
        enabled: revalidationEnabled,
        interval_hours: revalidationInterval,
        scope: revalidationScope,
        budget_per_day: revalidationBudget,
        concurrency: revalidationConcurrency,
        timeout: revalidationTimeout,
        zero_interval_hours: revalidationZeroInterval,
      });
      applyRevalidation(updated);
      toast.success("Key 复验计划已保存");
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "Key 复验保存失败");
    } finally {
      setSaving(false);
    }
  }

  async function changePassword() {
    if (newPassword.length < 12) {
      toast.error("新密码至少需要 12 个字符");
      return;
    }
    setPasswordSaving(true);
    try {
      await api.changePassword(currentPassword, newPassword);
      setCurrentPassword("");
      setNewPassword("");
      toast.success("密码已修改，旧会话将失效");
    } catch (exc) {
      toast.error(exc instanceof Error ? exc.message : "密码修改失败");
    } finally {
      setPasswordSaving(false);
    }
  }

  if (loading) {
    return (
      <div className="space-y-5">
        <PageHeader icon={ShieldCheck} title="设置" description="加载系统配置…" />
        <LoadingState label="正在读取系统设置…" />
      </div>
    );
  }

  if (error || !settings) {
    return (
      <div className="space-y-5">
        <PageHeader icon={ShieldCheck} title="设置" description="系统配置" />
        <ErrorState message={error || "设置数据为空"} onRetry={load} />
      </div>
    );
  }

  return (
    <div className="space-y-5">
      <PageHeader
        icon={ShieldCheck}
        title="设置"
        description="外观、凭据、扫描默认值和安全配置。敏感值只显示“已设置”，不会回显明文。"
        actions={
          settings.gitee_token_set ? (
            <Button
              variant="outline"
              size="sm"
              data-testid="clear-token"
              onClick={() => setClearTokenOpen(true)}
              disabled={saving}
            >
              <Trash2 className="size-4" />
              清除 Token
            </Button>
          ) : null
        }
      />

      <div className="grid gap-4 xl:grid-cols-2">
        <Card>
          <CardHeader>
            <CardTitle className="flex items-center gap-2 text-sm">
              <Palette className="size-4 text-primary" />
              外观设置
            </CardTitle>
            <CardDescription>模式与配色独立保存，刷新后保持。</CardDescription>
          </CardHeader>
          <CardContent className="space-y-4">
            <div className="space-y-2">
              <Label>显示模式</Label>
              <div className="grid grid-cols-3 gap-2">
                {themeModes.map((item) => {
                  const Icon = item.icon;
                  const active = theme === item.id;
                  return (
                    <button
                      key={item.id}
                      type="button"
                      aria-pressed={active}
                      onClick={() => setTheme(item.id)}
                      className={cn(
                        "flex items-center justify-center gap-2 rounded-lg border px-3 py-2 text-sm transition-colors",
                        active
                          ? "border-primary bg-primary/10 text-primary"
                          : "bg-transparent text-muted-foreground hover:bg-muted",
                      )}
                    >
                      <Icon className="size-4" />
                      {item.label}
                      {active ? <Check className="size-3" /> : null}
                    </button>
                  );
                })}
              </div>
            </div>
            <div className="space-y-2">
              <Label>主题配色</Label>
              <div className="grid gap-2 sm:grid-cols-2">
                {paletteOptions.map((item) => {
                  const active = palette === item.id;
                  return (
                    <button
                      key={item.id}
                      type="button"
                      aria-pressed={active}
                      onClick={() => setPalette(item.id as PaletteId)}
                      className={cn(
                        "flex items-center gap-2 rounded-lg border px-3 py-2 text-sm transition-colors",
                        active
                          ? "border-primary bg-primary/10 text-primary"
                          : "hover:bg-muted",
                      )}
                    >
                      <span
                        className="size-4 rounded-full border border-black/10 dark:border-white/20"
                        style={{ backgroundColor: item.swatch }}
                      />
                      {item.label}
                      {active ? <Check className="ml-auto size-3" /> : null}
                    </button>
                  );
                })}
              </div>
            </div>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle className="flex items-center gap-2 text-sm">
              <KeyRound className="size-4 text-primary" />
              Gitee Token
            </CardTitle>
            <CardDescription>
              仅用于扫描子进程的 Gitee API 请求。保存后只显示脱敏尾号。
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-4">
            <div className="flex flex-wrap items-center gap-2 text-sm">
              <span className="text-muted-foreground">当前状态：</span>
              {settings.gitee_token_set ? (
                <Badge variant="outline" className="font-mono">
                  已设置 · {settings.gitee_token_masked}
                </Badge>
              ) : (
                <Badge variant="outline">未设置</Badge>
              )}
            </div>
            {settings.gitee_token_updated_at ? (
              <div className="text-xs text-muted-foreground">
                Token 更新时间：{formatDateTime(settings.gitee_token_updated_at)}
              </div>
            ) : null}
            <div className="space-y-2">
              <Label>替换 Token</Label>
              <Input
                data-testid="gitee-token-input"
                type="password"
                value={token}
                onChange={(event) => setToken(event.target.value)}
                placeholder="粘贴新的 Gitee Token（留空表示不修改）"
                autoComplete="off"
              />
            </div>
            <div className="flex flex-wrap gap-2">
              <Button onClick={save} disabled={saving} data-testid="save-settings">
                {saving ? <Loader2 className="size-4 animate-spin" /> : <Save className="size-4" />}
                保存 Token 与扫描默认值
              </Button>
              {settings.gitee_token_set ? (
                <CopyButton value={settings.gitee_token_masked} label="复制脱敏值" />
              ) : null}
            </div>
            <p className="text-xs leading-5 text-muted-foreground">
              扫描子进程从加密存储读取 Token，不会写入任务参数、命令行或审计 payload。
            </p>
          </CardContent>
        </Card>
      </div>

      <Card>
        <CardHeader>
          <CardTitle className="text-sm">扫描默认参数</CardTitle>
          <CardDescription>
            新建扫描表单会自动加载这些值；每次扫描仍可单独覆盖。更多高级参数在扫描表单中分组配置。
          </CardDescription>
        </CardHeader>
        <CardContent className="space-y-5">
          <div className="grid gap-4 sm:grid-cols-2 xl:grid-cols-4">
            <div className="space-y-2">
              <Label>默认最大仓库数</Label>
              <Input
                data-testid="default-max-repos"
                type="number"
                min={1}
                value={maxRepos}
                onChange={(event) => setMaxRepos(Number(event.target.value))}
              />
            </div>
            <div className="space-y-2">
              <Label>默认扫描模式</Label>
              <Select
                value={scanMode}
                onValueChange={(value) =>
                  setScanMode(value as "head" | "full-history")
                }
                items={[
                  { value: "head", label: "仅当前版本（HEAD）" },
                  { value: "full-history", label: "完整历史" },
                ]}
              >
                <SelectTrigger data-testid="default-scan-mode">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="head">仅当前版本（HEAD）</SelectItem>
                  <SelectItem value="full-history">完整历史</SelectItem>
                </SelectContent>
              </Select>
            </div>
            <div className="space-y-2">
              <Label>HEAD 并发</Label>
              <Input
                data-testid="default-head-workers"
                type="number"
                min={1}
                value={headWorkers}
                onChange={(event) => setHeadWorkers(Number(event.target.value))}
              />
            </div>
            <div className="space-y-2">
              <Label>历史并发</Label>
              <Input
                data-testid="default-history-workers"
                type="number"
                min={1}
                value={historyWorkers}
                onChange={(event) => setHistoryWorkers(Number(event.target.value))}
              />
            </div>
          </div>
          <div className="space-y-2">
            <Label>Kingfisher 可执行文件路径</Label>
            <Input
              data-testid="kingfisher-input"
              value={kingfisher}
              onChange={(event) => setKingfisher(event.target.value)}
              placeholder="/opt/kingfisher/kingfisher"
            />
            <p className="text-xs text-muted-foreground">
              full-history 模式必需；HEAD 的 API 模式不需要。
              {settings.effective_kingfisher_bin
                ? ` 当前环境有效路径：${settings.effective_kingfisher_bin}`
                : ""}
              {settings.kingfisher_bin_source
                ? ` 来源：${
                    settings.kingfisher_bin_source === "settings"
                      ? "面板设置"
                      : settings.kingfisher_bin_source === "environment"
                        ? "环境变量"
                        : "未配置"
                  }`
                : ""}
            </p>
          </div>
          <div className="space-y-3 rounded-xl border p-3">
            <div>
              <div className="text-sm font-medium">独立 Key 验证层</div>
              <p className="mt-1 text-xs leading-5 text-muted-foreground">
                扫描、假 Key 过滤、验证完全解耦。存活 Key 产生后立即进入验证队列；
                有额度接口优先查额度，没有时自动拉取厂商模型列表并逐个发送最小请求，
                任一模型通过才判定可用。
              </p>
            </div>
            <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4">
              <div className="space-y-2">
                <Label>单请求超时（秒）</Label>
                <Input
                  data-testid="validation-timeout"
                  type="number"
                  min={1}
                  max={120}
                  value={validationTimeout}
                  onChange={(event) =>
                    setValidationTimeout(Number(event.target.value))
                  }
                />
              </div>
              <div className="space-y-2">
                <Label>手动验证超时（秒）</Label>
                <Input
                  data-testid="manual-validation-timeout"
                  type="number"
                  min={1}
                  max={300}
                  value={manualValidationTimeout}
                  onChange={(event) =>
                    setManualValidationTimeout(Number(event.target.value))
                  }
                />
                <p className="text-[11px] leading-4 text-muted-foreground">
                  手动验证 Key 的后端请求超时；默认 30 秒。
                </p>
              </div>
              <div className="space-y-2">
                <Label>验证并发</Label>
                <Input
                  data-testid="validation-concurrency"
                  type="number"
                  min={1}
                  max={64}
                  value={validationConcurrency}
                  onChange={(event) =>
                    setValidationConcurrency(Number(event.target.value))
                  }
                />
              </div>
              <label className="flex items-end justify-between gap-3 rounded-lg border bg-muted/20 px-3 py-2 text-sm">
                <span>
                  允许模型最小请求
                  <span className="block text-[11px] text-muted-foreground">
                    无额度接口时逐个探测模型；关闭后这类 Key 不判定有效
                  </span>
                </span>
                <Switch
                  data-testid="validation-minimal"
                  checked={validationMinimal}
                  onCheckedChange={setValidationMinimal}
                />
              </label>
            </div>
          </div>
          <Button onClick={save} disabled={saving} data-testid="save-scan-defaults">
            {saving ? <Loader2 className="size-4 animate-spin" /> : <Save className="size-4" />}
            保存扫描默认值
          </Button>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle className="flex items-center gap-2 text-sm">
            <CalendarClock className="size-4 text-primary" />
            定时扫描
          </CardTitle>
          <CardDescription>
            按固定间隔或每天固定时间自动创建扫描任务；同模式已有运行任务时会自动顺延，不会并发重复扫描。
          </CardDescription>
        </CardHeader>
        <CardContent className="space-y-4">
          <label className="flex items-center justify-between gap-3 rounded-lg border bg-muted/20 px-3 py-2 text-sm">
            <span>
              启用定时扫描
              <span className="block text-xs text-muted-foreground">
                下次运行：{schedule?.next_run_at ? formatDateTime(schedule.next_run_at) : "未启用"}
                {schedule?.last_run_at
                  ? ` · 上次：${formatDateTime(schedule.last_run_at)}`
                  : ""}
              </span>
            </span>
            <Switch
              data-testid="schedule-enabled"
              checked={scheduleEnabled}
              onCheckedChange={setScheduleEnabled}
            />
          </label>

          <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4">
            <div className="space-y-2">
              <Label>触发方式</Label>
              <Select
                value={scheduleMode}
                onValueChange={(value) =>
                  setScheduleMode(value as "interval" | "daily")
                }
                items={[
                  { value: "interval", label: "固定间隔" },
                  { value: "daily", label: "每天定时" },
                ]}
              >
                <SelectTrigger data-testid="schedule-mode">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="interval">固定间隔</SelectItem>
                  <SelectItem value="daily">每天定时</SelectItem>
                </SelectContent>
              </Select>
            </div>
            {scheduleMode === "interval" ? (
              <div className="space-y-2">
                <Label>间隔分钟</Label>
                <Input
                  data-testid="schedule-interval"
                  type="number"
                  min={1}
                  value={scheduleInterval}
                  onChange={(event) =>
                    setScheduleInterval(Number(event.target.value))
                  }
                />
              </div>
            ) : (
              <div className="space-y-2">
                <Label>每天时间</Label>
                <Input
                  data-testid="schedule-daily-time"
                  type="time"
                  value={scheduleDailyTime}
                  onChange={(event) => setScheduleDailyTime(event.target.value)}
                />
              </div>
            )}
            <div className="space-y-2">
              <Label>扫描模式</Label>
              <Select
                value={scheduleScanMode}
                onValueChange={(value) =>
                  setScheduleScanMode(value as "head" | "full-history")
                }
                items={[
                  { value: "head", label: "仅当前版本" },
                  { value: "full-history", label: "完整历史" },
                ]}
              >
                <SelectTrigger data-testid="schedule-scan-mode">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="head">仅当前版本</SelectItem>
                  <SelectItem value="full-history">完整历史</SelectItem>
                </SelectContent>
              </Select>
            </div>
            <div className="space-y-2">
              <Label>最大仓库数</Label>
              <Input
                data-testid="schedule-max-repos"
                type="number"
                min={1}
                value={scheduleMaxRepos}
                onChange={(event) =>
                  setScheduleMaxRepos(Number(event.target.value))
                }
              />
            </div>
            <div className="space-y-2">
              <Label>创建时间范围（天）</Label>
              <Input
                type="number"
                min={0}
                value={scheduleSinceDays}
                onChange={(event) =>
                  setScheduleSinceDays(Number(event.target.value))
                }
              />
            </div>
            <RangeInput
              label="Star 范围"
              minValue={scheduleMinStars}
              maxValue={scheduleMaxStars}
              onMinChange={setScheduleMinStars}
              onMaxChange={setScheduleMaxStars}
            />
            <RangeInput
              label="Fork 范围"
              minValue={scheduleMinForks}
              maxValue={scheduleMaxForks}
              onMinChange={setScheduleMinForks}
              onMaxChange={setScheduleMaxForks}
            />
            <label className="flex items-end justify-between gap-3 rounded-lg border bg-muted/20 px-3 py-2 text-sm">
              <span>
                只走关键词发现
                <span className="block text-[11px] text-muted-foreground">
                  推荐保持开启
                </span>
              </span>
              <Switch
                checked={scheduleKeywordOnly}
                onCheckedChange={setScheduleKeywordOnly}
              />
            </label>
          </div>

          {schedule?.last_error ? (
            <div className="rounded-lg border border-amber-500/30 bg-amber-500/5 px-3 py-2 text-xs text-amber-700 dark:text-amber-400">
              上次调度错误：{schedule.last_error}
            </div>
          ) : null}

          <div className="flex flex-wrap items-center gap-2">
            <Button
              onClick={saveSchedule}
              disabled={saving}
              data-testid="save-schedule"
            >
              {saving ? (
                <Loader2 className="size-4 animate-spin" />
              ) : (
                <Save className="size-4" />
              )}
              保存定时扫描
            </Button>
            <Button
              variant="outline"
              onClick={runScheduleNow}
              disabled={saving}
              data-testid="run-schedule-now"
            >
              <Play className="size-4" />
              立即运行一次
            </Button>
            {schedule?.last_run_id ? (
              <Button variant="ghost" size="sm" render={<a href={`/runs/${schedule.last_run_id}`} />}>
                查看上次任务
              </Button>
            ) : null}
          </div>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle className="flex items-center gap-2 text-sm">
            <RefreshCw className="size-4 text-primary" />
            Key 复验计划
          </CardTitle>
          <CardDescription>
            独立于扫描任务，按预算周期复验有效 Key 和额度负 Key，及时发现过期、封禁或充值恢复。
          </CardDescription>
        </CardHeader>
        <CardContent className="space-y-4">
          <label className="flex items-center justify-between gap-3 rounded-lg border bg-muted/20 px-3 py-2 text-sm">
            <span>
              启用 Key 复验
              <span className="block text-xs text-muted-foreground">
                上次运行：
                {revalidation?.last_run_at
                  ? formatDateTime(revalidation.last_run_at)
                  : "尚未运行"}
              </span>
            </span>
            <Switch
              data-testid="revalidation-enabled"
              checked={revalidationEnabled}
              onCheckedChange={setRevalidationEnabled}
            />
          </label>
          <div className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4">
            <div className="space-y-2">
              <Label>有效 Key 间隔（小时）</Label>
              <Input
                data-testid="revalidation-interval"
                type="number"
                min={1}
                value={revalidationInterval}
                onChange={(event) =>
                  setRevalidationInterval(Number(event.target.value))
                }
              />
            </div>
            <div className="space-y-2">
              <Label>复验范围</Label>
              <Select
                value={revalidationScope}
                onValueChange={(value) =>
                  setRevalidationScope(
                    value as "valid" | "quota_negative" | "all",
                  )
                }
                items={[
                  { value: "valid", label: "只复验有效 Key" },
                  { value: "quota_negative", label: "有效且额度负/零余额" },
                  { value: "all", label: "全部已验证 Key" },
                ]}
              >
                <SelectTrigger data-testid="revalidation-scope">
                  <SelectValue />
                </SelectTrigger>
                <SelectContent>
                  <SelectItem value="valid">只复验有效 Key</SelectItem>
                  <SelectItem value="quota_negative">有效且额度负/零余额</SelectItem>
                  <SelectItem value="all">全部已验证 Key</SelectItem>
                </SelectContent>
              </Select>
            </div>
            <div className="space-y-2">
              <Label>每日预算（次）</Label>
              <Input
                type="number"
                min={1}
                value={revalidationBudget}
                onChange={(event) =>
                  setRevalidationBudget(Number(event.target.value))
                }
              />
            </div>
            <div className="space-y-2">
              <Label>0 余额冷却（小时）</Label>
              <Input
                type="number"
                min={1}
                value={revalidationZeroInterval}
                onChange={(event) =>
                  setRevalidationZeroInterval(Number(event.target.value))
                }
              />
            </div>
            <div className="space-y-2">
              <Label>验证并发</Label>
              <Input
                type="number"
                min={1}
                max={32}
                value={revalidationConcurrency}
                onChange={(event) =>
                  setRevalidationConcurrency(Number(event.target.value))
                }
              />
            </div>
            <div className="space-y-2">
              <Label>单请求超时（秒）</Label>
              <Input
                type="number"
                min={1}
                value={revalidationTimeout}
                onChange={(event) =>
                  setRevalidationTimeout(Number(event.target.value))
                }
              />
            </div>
          </div>
          {revalidation?.last_error ? (
            <div className="rounded-lg border border-amber-500/30 bg-amber-500/5 px-3 py-2 text-xs text-amber-700 dark:text-amber-400">
              上次复验错误：{revalidation.last_error}
            </div>
          ) : null}
          <Button
            onClick={saveRevalidation}
            disabled={saving}
            data-testid="save-revalidation"
          >
            {saving ? (
              <Loader2 className="size-4 animate-spin" />
            ) : (
              <Save className="size-4" />
            )}
            保存 Key 复验计划
          </Button>
        </CardContent>
      </Card>

      <div className="grid gap-4 xl:grid-cols-2">
        <Card>
          <CardHeader>
            <CardTitle className="text-sm">修改管理员密码</CardTitle>
            <CardDescription>
              修改后旧会话将失效，需要重新登录。至少 12 个字符。
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-3">
            <Input
              data-testid="current-password"
              type="password"
              placeholder="当前密码"
              value={currentPassword}
              onChange={(event) => setCurrentPassword(event.target.value)}
              autoComplete="current-password"
            />
            <Input
              data-testid="new-password"
              type="password"
              placeholder="新密码（12+ 字符）"
              value={newPassword}
              onChange={(event) => setNewPassword(event.target.value)}
              autoComplete="new-password"
            />
            <Button
              data-testid="change-password"
              variant="outline"
              onClick={changePassword}
              disabled={passwordSaving || !currentPassword || !newPassword}
            >
              {passwordSaving ? <Loader2 className="size-4 animate-spin" /> : null}
              修改密码
            </Button>
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle className="text-sm">安全与部署说明</CardTitle>
            <CardDescription>企业级部署注意事项</CardDescription>
          </CardHeader>
          <CardContent className="space-y-3 text-sm text-muted-foreground">
            <div className="rounded-lg border bg-muted/20 p-3">
              <div className="font-medium text-foreground">原始 Key 保护</div>
              <p className="mt-1 text-xs leading-5">
                Key、line_text 和 Gitee Token 使用 Fernet 加密存储；查看原值、原始导出和状态修改
                均写入审计。
              </p>
            </div>
            <div className="rounded-lg border bg-muted/20 p-3">
              <div className="font-medium text-foreground">公网部署</div>
              <p className="mt-1 text-xs leading-5">
                面板只应通过 HTTPS 和宿主机 Nginx 暴露；容器端口绑定 127.0.0.1。占位 secret/password
                会被后端拒绝启动。
              </p>
            </div>
            <div className="rounded-lg border bg-muted/20 p-3">
              <div className="font-medium text-foreground">数据备份</div>
              <p className="mt-1 text-xs leading-5">
                升级前备份 <code>deploy/data/panel.db</code> 与{" "}
                <code>deploy/data/runs/</code>。SQLite 运行在 WAL 模式。
              </p>
            </div>
          </CardContent>
        </Card>
      </div>
      {systemInfo ? (
        <Card>
          <CardHeader>
            <CardTitle className="flex items-center gap-2 text-sm">
              <Server className="size-4 text-primary" />
              系统信息
            </CardTitle>
            <CardDescription>运行环境、存储路径和并发状态</CardDescription>
          </CardHeader>
          <CardContent className="grid gap-3 sm:grid-cols-2 xl:grid-cols-4">
            <div className="rounded-lg border bg-muted/20 p-3">
              <div className="text-xs text-muted-foreground">版本</div>
              <div className="mt-1 font-mono text-sm">{systemInfo.version}</div>
            </div>
            <div className="rounded-lg border bg-muted/20 p-3">
              <div className="text-xs text-muted-foreground">活动任务</div>
              <div className="mt-1 font-medium">
                {systemInfo.active_runs} / {systemInfo.max_active_runs}
              </div>
            </div>
            <div className="rounded-lg border bg-muted/20 p-3">
              <div className="flex items-center gap-1 text-xs text-muted-foreground">
                <HardDrive className="size-3" /> 可用磁盘
              </div>
              <div className="mt-1 font-medium">
                {formatBytes(systemInfo.disk_free_bytes)}
              </div>
            </div>
            <div className="rounded-lg border bg-muted/20 p-3">
              <div className="flex items-center gap-1 text-xs text-muted-foreground">
                <Database className="size-3" /> 数据库
              </div>
              <div className="mt-1 break-all font-mono text-xs">
                {systemInfo.db_path}
              </div>
            </div>
            <div className="rounded-lg border bg-muted/20 p-3 sm:col-span-2">
              <div className="text-xs text-muted-foreground">工作目录 / 报告目录</div>
              <div className="mt-1 break-all font-mono text-xs">
                {systemInfo.workspace}
                <br />
                {systemInfo.runs_dir}
                <br />
                {systemInfo.reports_dir}
              </div>
            </div>
          </CardContent>
        </Card>
      ) : null}

      <ConfirmDialog
        open={clearTokenOpen}
        onOpenChange={setClearTokenOpen}
        title="清除 Gitee Token？"
        description="清除后，新建扫描子进程将没有面板保存的 Token，直到你重新填写。"
        confirmLabel="确认清除"
        danger
        onConfirm={clearToken}
      />
    </div>
  );
}

function formatBytes(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return "—";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let size = value;
  let unit = 0;
  while (size >= 1024 && unit < units.length - 1) {
    size /= 1024;
    unit += 1;
  }
  return `${size.toFixed(unit === 0 ? 0 : 1)} ${units[unit]}`;
}

function RangeInput({
  label,
  minValue,
  maxValue,
  onMinChange,
  onMaxChange,
}: {
  label: string;
  minValue: number;
  maxValue: number;
  onMinChange: (value: number) => void;
  onMaxChange: (value: number) => void;
}) {
  return (
    <div className="space-y-2">
      <Label>{label}</Label>
      <div className="flex items-center gap-2">
        <Input
          type="number"
          min={0}
          value={minValue}
          onChange={(event) => onMinChange(Number(event.target.value))}
          aria-label={`${label}下限`}
        />
        <span className="text-xs text-muted-foreground">至</span>
        <Input
          type="number"
          min={0}
          value={maxValue}
          onChange={(event) => onMaxChange(Number(event.target.value))}
          aria-label={`${label}上限`}
        />
      </div>
    </div>
  );
}
