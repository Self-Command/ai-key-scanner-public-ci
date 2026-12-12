"use client";

import {
  Bar,
  BarChart,
  CartesianGrid,
  Cell,
  Line,
  LineChart,
  Pie,
  PieChart,
  ResponsiveContainer,
  Tooltip,
  XAxis,
  YAxis,
} from "recharts";

import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { EmptyState } from "@/components/ui-kit";
import {
  findingStatusLabels,
  providerLabels,
  labelOf,
} from "@/lib/labels";
import type { DashboardSummary, Timeseries } from "@/lib/types";

const CHART_COLORS = [
  "var(--chart-1)",
  "var(--chart-2)",
  "var(--chart-3)",
  "var(--chart-4)",
  "var(--chart-5)",
];

const tooltipStyle = {
  background: "var(--popover)",
  border: "1px solid var(--border)",
  borderRadius: 10,
  color: "var(--popover-foreground)",
  fontSize: 12,
  boxShadow: "0 10px 30px color-mix(in oklch, black 15%, transparent)",
};

export function DashboardCharts({
  timeseries,
  summary,
}: {
  timeseries: Timeseries[];
  summary: DashboardSummary;
}) {
  const providerData = summary.by_provider.map((item) => ({
    ...item,
    label: labelOf(providerLabels, item.name),
  }));
  const statusData = summary.by_status.map((item) => ({
    ...item,
    label: labelOf(findingStatusLabels, item.name),
  }));

  return (
    <div className="grid gap-4 xl:grid-cols-2">
      <Card>
        <CardHeader>
          <CardTitle className="text-sm">近 14 天命中趋势</CardTitle>
          <CardDescription>按发现时间统计的 Key 候选数量</CardDescription>
        </CardHeader>
        <CardContent className="h-64">
          <ResponsiveContainer width="100%" height="100%" minWidth={0} minHeight={200}>
            <LineChart data={timeseries} margin={{ left: -18, right: 8, top: 6 }}>
              <CartesianGrid stroke="var(--border)" strokeDasharray="3 3" vertical={false} />
              <XAxis
                dataKey="date"
                tick={{ fontSize: 11, fill: "var(--muted-foreground)" }}
                axisLine={{ stroke: "var(--border)" }}
                tickLine={false}
              />
              <YAxis
                allowDecimals={false}
                tick={{ fontSize: 11, fill: "var(--muted-foreground)" }}
                axisLine={false}
                tickLine={false}
                width={36}
              />
              <Tooltip
                contentStyle={tooltipStyle}
                labelFormatter={(value) => `日期：${value}`}
                formatter={(value) => [String(value), "命中"]}
              />
              <Line
                type="monotone"
                dataKey="count"
                stroke="var(--chart-1)"
                strokeWidth={2.5}
                dot={false}
                activeDot={{ r: 4 }}
              />
            </LineChart>
          </ResponsiveContainer>
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle className="text-sm">厂商分布</CardTitle>
          <CardDescription>按 AI 厂商统计的命中数量</CardDescription>
        </CardHeader>
        <CardContent className="h-64">
          {providerData.length ? (
            <ResponsiveContainer width="100%" height="100%" minWidth={0} minHeight={200}>
              <BarChart data={providerData} layout="vertical" margin={{ left: 20 }}>
                <CartesianGrid
                  stroke="var(--border)"
                  strokeDasharray="3 3"
                  horizontal={false}
                />
                <XAxis
                  type="number"
                  allowDecimals={false}
                  tick={{ fontSize: 11, fill: "var(--muted-foreground)" }}
                  axisLine={false}
                  tickLine={false}
                />
                <YAxis
                  type="category"
                  dataKey="label"
                  width={108}
                  tick={{ fontSize: 11, fill: "var(--muted-foreground)" }}
                  axisLine={false}
                  tickLine={false}
                />
                <Tooltip
                  contentStyle={tooltipStyle}
                  formatter={(value) => [String(value), "命中"]}
                />
                <Bar
                  dataKey="count"
                  fill="var(--chart-2)"
                  radius={[0, 5, 5, 0]}
                  barSize={18}
                />
              </BarChart>
            </ResponsiveContainer>
          ) : (
            <EmptyState title="暂无厂商数据" description="完成扫描后这里会显示厂商分布" />
          )}
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle className="text-sm">候选状态分布</CardTitle>
          <CardDescription>假 Key、待验证、低置信度等状态占比</CardDescription>
        </CardHeader>
        <CardContent className="h-64">
          {statusData.length ? (
            <div className="flex h-full items-center gap-3">
              <div className="h-full flex-1">
            <ResponsiveContainer width="100%" height="100%" minWidth={0} minHeight={200}>
                  <PieChart>
                    <Pie
                      data={statusData}
                      dataKey="count"
                      nameKey="label"
                      innerRadius={52}
                      outerRadius={84}
                      paddingAngle={2}
                    >
                      {statusData.map((item, index) => (
                        <Cell
                          key={item.name}
                          fill={CHART_COLORS[index % CHART_COLORS.length]}
                          stroke="var(--card)"
                        />
                      ))}
                    </Pie>
                    <Tooltip contentStyle={tooltipStyle} />
                  </PieChart>
                </ResponsiveContainer>
              </div>
              <div className="w-40 shrink-0 space-y-1.5">
                {statusData.map((item, index) => (
                  <div
                    key={item.name}
                    className="flex items-center gap-2 text-xs text-muted-foreground"
                  >
                    <span
                      className="size-2.5 rounded-full"
                      style={{
                        background: CHART_COLORS[index % CHART_COLORS.length],
                      }}
                    />
                    <span className="min-w-0 flex-1 truncate">{item.label}</span>
                    <span className="font-medium text-foreground">{item.count}</span>
                  </div>
                ))}
              </div>
            </div>
          ) : (
            <EmptyState title="暂无状态数据" description="完成扫描后这里会显示状态占比" />
          )}
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle className="text-sm">扫描覆盖摘要</CardTitle>
          <CardDescription>最近一次任务声明的覆盖范围</CardDescription>
        </CardHeader>
        <CardContent>
          <CoverageSummary coverage={summary.coverage} />
        </CardContent>
      </Card>
    </div>
  );
}

export function CoverageSummary({
  coverage,
}: {
  coverage: Record<string, unknown>;
}) {
  if (!Object.keys(coverage).length) {
    return (
      <EmptyState
        title="尚无覆盖信息"
        description="运行一次真实扫描后，这里会显示覆盖模式和历史边界"
      />
    );
  }

  const mode = String(coverage.mode ?? "—");
  const exhaustive = coverage.exhaustive_full_history;
  const bounds = coverage.history_bounds;
  const note = String(coverage.exhaustive_note ?? "");
  const detector = String(coverage.detector ?? "");
  const historyCoverage = String(coverage.history_coverage ?? "");
  const headCoverage = String(coverage.head_coverage ?? "");

  return (
    <div className="space-y-3">
      <div className="grid grid-cols-2 gap-2">
        <div className="rounded-lg border bg-muted/30 p-3">
          <div className="text-[11px] text-muted-foreground">覆盖模式</div>
          <div className="mt-1 text-sm font-medium">
            {mode === "head_only"
              ? "仅当前版本"
              : mode === "full_history_only"
                ? "仅完整历史"
                : mode}
          </div>
        </div>
        <div className="rounded-lg border bg-muted/30 p-3">
          <div className="text-[11px] text-muted-foreground">完整历史</div>
          <div className="mt-1 text-sm font-medium">
            {exhaustive === true ? "是" : exhaustive === false ? "否（受限窗口）" : "—"}
          </div>
        </div>
        <div className="rounded-lg border bg-muted/30 p-3">
          <div className="text-[11px] text-muted-foreground">HEAD 覆盖</div>
          <div className="mt-1 line-clamp-2 text-xs">{headCoverage || "—"}</div>
        </div>
        <div className="rounded-lg border bg-muted/30 p-3">
          <div className="text-[11px] text-muted-foreground">历史覆盖</div>
          <div className="mt-1 line-clamp-2 text-xs">{historyCoverage || "—"}</div>
        </div>
      </div>
      <div className="flex flex-wrap gap-1.5 text-[11px]">
        <span className="rounded-full border bg-background px-2 py-1">
          检测器：{detector || "—"}
        </span>
        <span className="rounded-full border bg-background px-2 py-1">
          历史边界：{Array.isArray(bounds) && bounds.length ? `${bounds.length} 项` : "无"}
        </span>
      </div>
      {note ? (
        <p className="rounded-lg bg-primary/5 px-3 py-2 text-xs leading-5 text-muted-foreground">
          {note}
        </p>
      ) : null}
      {Array.isArray(bounds) && bounds.length ? (
        <details className="rounded-lg border bg-muted/20 p-2 text-xs">
          <summary className="cursor-pointer text-muted-foreground">
            查看历史边界
          </summary>
          <pre className="mt-2 max-h-32 overflow-auto text-[11px]">
            {JSON.stringify(bounds, null, 2)}
          </pre>
        </details>
      ) : null}
    </div>
  );
}
