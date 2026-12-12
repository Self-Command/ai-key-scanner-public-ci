"use client";

import { CalendarRange, RotateCcw } from "lucide-react";
import { useMemo } from "react";

import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { cn } from "@/lib/utils";

type RangePreset = {
  id: string;
  label: string;
  days: number;
};

const PRESETS: RangePreset[] = [
  { id: "24h", label: "最近 24 小时", days: 1 },
  { id: "7d", label: "最近 7 天", days: 7 },
  { id: "30d", label: "最近 30 天", days: 30 },
];

function toLocalInput(value: string): string {
  if (!value) return "";
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return "";
  const pad = (part: number) => String(part).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(
    date.getDate(),
  )}T${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function fromLocalInput(value: string): string {
  if (!value) return "";
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? "" : date.toISOString();
}

function formatDateTime(value: string): string {
  if (!value) return "未设置";
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return "无效时间";
  return new Intl.DateTimeFormat("zh-CN", {
    month: "2-digit",
    day: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
    hour12: false,
  }).format(date);
}

function rangeForDays(days: number) {
  const before = new Date();
  const after = new Date(before.getTime() - days * 24 * 60 * 60 * 1000);
  return { after: after.toISOString(), before: before.toISOString() };
}

export function DateTimeRangePicker({
  after,
  before,
  onChange,
  className,
  disabled = false,
}: {
  after: string;
  before: string;
  onChange: (next: { after: string; before: string }) => void;
  className?: string;
  disabled?: boolean;
}) {
  const activePreset = useMemo(() => {
    if (!after && !before) return "";
    const afterTime = new Date(after).getTime();
    const beforeTime = new Date(before).getTime();
    if (!Number.isFinite(afterTime) || !Number.isFinite(beforeTime)) return "";
    const days = Math.round((beforeTime - afterTime) / (24 * 60 * 60 * 1000));
    return PRESETS.find((preset) => Math.abs(preset.days - days) <= 1)?.id ?? "";
  }, [after, before]);

  function applyPreset(preset: RangePreset) {
    onChange(rangeForDays(preset.days));
  }

  function clear() {
    onChange({ after: "", before: "" });
  }

  return (
    <div className={cn("space-y-3", className)}>
      <div className="flex flex-wrap items-center gap-2">
        <span className="mr-1 inline-flex items-center gap-1.5 text-xs font-medium text-muted-foreground">
          <CalendarRange className="size-3.5" />
          仓库创建时间
        </span>
        {PRESETS.map((preset) => (
          <Button
            key={preset.id}
            type="button"
            size="sm"
            variant={activePreset === preset.id ? "default" : "outline"}
            className="h-7 rounded-full px-3 text-xs"
            disabled={disabled}
            onClick={() => applyPreset(preset)}
          >
            {preset.label}
          </Button>
        ))}
        {after || before ? (
          <Button
            type="button"
            size="sm"
            variant="ghost"
            className="h-7 rounded-full px-2 text-xs"
            disabled={disabled}
            onClick={clear}
          >
            <RotateCcw className="size-3" />
            清空
          </Button>
        ) : null}
      </div>

      <div
        className={cn(
          "grid gap-3 rounded-xl border bg-background/60 p-3 sm:grid-cols-[1fr_auto_1fr]",
        )}
      >
        <div className="col-span-full text-[11px] text-muted-foreground">
          也可以直接选择日期和时间
        </div>
        <label className="space-y-1.5">
          <span className="text-xs font-medium text-muted-foreground">开始</span>
          <Input
            data-testid="created-after"
            type="datetime-local"
            className="h-9 bg-card"
            value={toLocalInput(after)}
            disabled={disabled}
            onChange={(event) =>
              onChange({ after: fromLocalInput(event.target.value), before })
            }
          />
        </label>
        <span className="hidden self-end pb-2 text-xs text-muted-foreground sm:block">
          至
        </span>
        <label className="space-y-1.5">
          <span className="text-xs font-medium text-muted-foreground">结束</span>
          <Input
            data-testid="created-before"
            type="datetime-local"
            className="h-9 bg-card"
            value={toLocalInput(before)}
            disabled={disabled}
            onChange={(event) =>
              onChange({ after, before: fromLocalInput(event.target.value) })
            }
          />
        </label>
      </div>

      <div className="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
        <span className="rounded-md bg-muted px-2 py-1">
          {formatDateTime(after)} → {formatDateTime(before)}
        </span>
        <span>按仓库创建时间过滤；结束时间为开区间。</span>
      </div>
    </div>
  );
}
