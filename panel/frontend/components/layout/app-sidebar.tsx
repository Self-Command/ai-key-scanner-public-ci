"use client";

import Link from "next/link";
import { usePathname } from "next/navigation";
import {
  Activity,
  GitBranch,
  KeyRound,
  LayoutDashboard,
  Radar,
  ScrollText,
  Search,
  Settings,
  ShieldCheck,
  Sparkles,
} from "lucide-react";

import { cn } from "@/lib/utils";

const navigation = [
  {
    title: "概览",
    items: [
      { href: "/", label: "仪表盘", icon: LayoutDashboard },
    ],
  },
  {
    title: "扫描与结果",
    items: [
      { href: "/runs", label: "扫描任务", icon: Activity },
      { href: "/findings", label: "命中结果", icon: KeyRound },
      { href: "/repositories", label: "仓库", icon: GitBranch },
    ],
  },
  {
    title: "分析与质量",
    items: [
      { href: "/coverage", label: "覆盖分析", icon: Radar },
      { href: "/keywords", label: "关键词引擎", icon: Search },
      { href: "/validations", label: "Key 验证", icon: ShieldCheck },
    ],
  },
  {
    title: "系统",
    items: [
      { href: "/settings", label: "设置", icon: Settings },
      { href: "/audit", label: "审计日志", icon: ScrollText },
    ],
  },
];

export function AppSidebar({
  onNavigate,
  compact = false,
}: {
  onNavigate?: () => void;
  compact?: boolean;
}) {
  const pathname = usePathname();
  return (
    <div className="flex h-full flex-col">
      <Link
        href="/"
        onClick={onNavigate}
        className={cn(
          "flex h-16 shrink-0 items-center gap-3 border-b px-4",
          compact && "justify-center px-2",
        )}
      >
        <div className="brand-surface flex size-9 shrink-0 items-center justify-center rounded-xl border text-primary shadow-sm">
          <KeyRound className="size-4.5" />
        </div>
        {!compact ? (
          <div className="min-w-0">
            <div className="truncate text-sm font-semibold leading-none">
              Gitee Key 扫描
            </div>
            <div className="mt-1 truncate text-[11px] text-muted-foreground">
              安全运营控制台
            </div>
          </div>
        ) : null}
      </Link>

      <nav className="flex-1 space-y-5 overflow-y-auto px-2 py-4">
        {navigation.map((group) => (
          <div key={group.title}>
            {!compact ? (
              <div className="px-3 pb-2 text-[11px] font-medium tracking-wider text-muted-foreground">
                {group.title}
              </div>
            ) : (
              <div className="mx-auto mb-2 h-px w-8 bg-border" />
            )}
            <div className="space-y-1">
              {group.items.map((item) => {
                const active =
                  item.href === "/"
                    ? pathname === "/"
                    : pathname.startsWith(item.href);
                const Icon = item.icon;
                return (
                  <Link
                    key={item.href}
                    href={item.href}
                    onClick={onNavigate}
                    title={compact ? item.label : undefined}
                    aria-label={item.label}
                    className={cn(
                      "group relative flex items-center gap-3 rounded-lg px-3 py-2 text-sm text-muted-foreground transition-colors hover:bg-sidebar-accent hover:text-sidebar-accent-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-sidebar-ring",
                      active &&
                        "bg-sidebar-accent font-medium text-sidebar-accent-foreground shadow-sm",
                      compact && "justify-center px-0",
                    )}
                  >
                    {active ? (
                      <span className="absolute inset-y-2 left-0 w-0.5 rounded-full bg-sidebar-primary" />
                    ) : null}
                    <Icon
                      className={cn(
                        "size-4 shrink-0",
                        active && "text-sidebar-primary",
                      )}
                    />
                    {!compact ? <span className="truncate">{item.label}</span> : null}
                  </Link>
                );
              })}
            </div>
          </div>
        ))}
      </nav>

      <div
        className={cn(
          "border-t p-3 text-[11px] text-muted-foreground",
          compact && "flex justify-center p-4",
        )}
      >
        {compact ? (
          <Sparkles className="size-4" />
        ) : (
          <div className="rounded-lg border bg-background/50 p-3">
            <div className="flex items-center gap-2 font-medium text-foreground">
              <Sparkles className="size-3.5 text-primary" />
              单管理员安全控制台
            </div>
            <p className="mt-1 leading-relaxed">
              Key 加密存储 · 原值访问审计 · HEAD / 历史独立扫描
            </p>
          </div>
        )}
      </div>
    </div>
  );
}
