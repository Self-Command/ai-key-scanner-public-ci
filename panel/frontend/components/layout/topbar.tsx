"use client";

import {
  ChevronDown,
  LogOut,
  Menu,
  PanelLeftClose,
  PanelLeftOpen,
  Radio,
  Settings,
  UserRound,
} from "lucide-react";
import Link from "next/link";
import { usePathname, useRouter } from "next/navigation";
import { useEffect, useState } from "react";

import { AppSidebar } from "@/components/layout/app-sidebar";
import { ThemeMenu } from "@/components/layout/theme-menu";
import { useRealtime, useRealtimeRefresh } from "@/components/realtime-provider";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Sheet, SheetContent, SheetTitle, SheetTrigger } from "@/components/ui/sheet";
import { api } from "@/lib/api";
import { runStatusLabels, shortId } from "@/lib/labels";
import type { Identity, Run } from "@/lib/types";

const pageTitles: Record<string, string> = {
  "/": "仪表盘",
  "/runs": "扫描任务",
  "/findings": "命中结果",
  "/repositories": "仓库",
  "/coverage": "覆盖分析",
  "/keywords": "关键词引擎",
  "/validations": "Key 验证",
  "/settings": "设置",
  "/audit": "审计日志",
};

function currentTitle(pathname: string) {
  if (pathname.startsWith("/runs/")) return "任务详情";
  return pageTitles[pathname] ?? "控制台";
}

export function Topbar({
  collapsed,
  onToggleSidebar,
}: {
  collapsed: boolean;
  onToggleSidebar: () => void;
}) {
  const router = useRouter();
  const pathname = usePathname();
  const [identity, setIdentity] = useState<Identity | null>(null);
  const [activeRuns, setActiveRuns] = useState<Run[]>([]);
  const [open, setOpen] = useState(false);
  const realtime = useRealtime();

  function refreshActiveRuns() {
    Promise.all([
      api.runs({ status: "running", page_size: 3 }),
      api.runs({ status: "queued", page_size: 3 }),
      api.runs({ status: "stopping", page_size: 3 }),
    ])
      .then(([running, queued, stopping]) =>
        setActiveRuns([...running.items, ...queued.items, ...stopping.items]),
      )
      .catch(() => setActiveRuns([]));
  }

  useEffect(() => {
    api.me().then(setIdentity).catch(() => undefined);
    refreshActiveRuns();
    const timer = window.setInterval(refreshActiveRuns, 30_000);
    return () => window.clearInterval(timer);
  }, [pathname]);

  useRealtimeRefresh(["run.status", "run.deleted"], refreshActiveRuns, 200);

  async function logout() {
    try {
      await api.logout();
    } finally {
      router.replace("/login");
    }
  }

  return (
    <header className="sticky top-0 z-30 flex h-16 items-center justify-between gap-3 border-b bg-background/80 px-4 backdrop-blur-xl md:px-6">
      <div className="flex min-w-0 items-center gap-2">
        <Button
          variant="ghost"
          size="icon"
          className="hidden md:inline-flex"
          aria-label={collapsed ? "展开侧边栏" : "收起侧边栏"}
          onClick={onToggleSidebar}
        >
          {collapsed ? (
            <PanelLeftOpen className="size-4" />
          ) : (
            <PanelLeftClose className="size-4" />
          )}
        </Button>
        <Sheet open={open} onOpenChange={setOpen}>
          <SheetTrigger
            render={
              <Button
                variant="ghost"
                size="icon"
                className="md:hidden"
                aria-label="打开导航"
              />
            }
          >
            <Menu className="size-4" />
          </SheetTrigger>
          <SheetContent side="left" className="w-72 p-0">
            <SheetTitle className="sr-only">导航</SheetTitle>
            <AppSidebar onNavigate={() => setOpen(false)} />
          </SheetContent>
        </Sheet>
        <div className="hidden min-w-0 items-center gap-2 text-sm text-muted-foreground sm:flex">
          <span>控制台</span>
          <span>/</span>
          <span className="truncate font-medium text-foreground">
            {currentTitle(pathname)}
          </span>
        </div>
        {activeRuns.length > 0 ? (
          <DropdownMenu>
            <DropdownMenuTrigger
              render={
                <Button variant="outline" size="sm" className="max-w-48 gap-2 rounded-full" />
              }
            >
              <Radio className="size-3 animate-pulse text-emerald-500" />
              <span className="truncate">
                {activeRuns.length} 个任务运行中
              </span>
              <ChevronDown className="size-3" />
            </DropdownMenuTrigger>
            <DropdownMenuContent align="start" className="w-64">
              <DropdownMenuGroup>
                <DropdownMenuLabel>活动任务</DropdownMenuLabel>
                {activeRuns.map((run) => (
                  <DropdownMenuItem
                    key={run.id}
                    className="gap-2"
                    onClick={() => router.push(`/runs/${run.id}`)}
                  >
                    <span className="font-mono text-xs">{shortId(run.id, 8)}</span>
                    <span className="text-muted-foreground">
                      {runStatusLabels[run.status] ?? run.status}
                    </span>
                  </DropdownMenuItem>
                ))}
              </DropdownMenuGroup>
            </DropdownMenuContent>
          </DropdownMenu>
        ) : (
          <span className="hidden rounded-full border px-3 py-1 text-xs text-muted-foreground lg:inline">
            当前空闲
          </span>
        )}
        <span
          className="hidden items-center gap-1.5 rounded-full border px-2.5 py-1 text-[11px] text-muted-foreground sm:flex"
          title={
            realtime.status === "connected"
              ? "实时事件流已连接"
              : "实时事件流正在重连"
          }
        >
          <span
            className={
              realtime.status === "connected"
                ? "size-1.5 animate-pulse rounded-full bg-emerald-500"
                : "size-1.5 animate-pulse rounded-full bg-amber-500"
            }
          />
          {realtime.status === "connected" ? "实时" : "重连中"}
        </span>
      </div>
      <div className="flex items-center gap-1.5">
        <ThemeMenu />
        <DropdownMenu>
          <DropdownMenuTrigger
            render={
              <Button variant="ghost" size="sm" className="gap-2 pl-2 pr-1.5" />
            }
          >
            <span className="flex size-7 items-center justify-center rounded-full bg-primary text-primary-foreground">
              <UserRound className="size-3.5" />
            </span>
            <span className="hidden max-w-28 truncate text-sm md:inline">
              {identity?.username ?? "管理员"}
            </span>
            <ChevronDown className="size-3" />
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end" className="w-52">
            <DropdownMenuGroup>
              <DropdownMenuLabel>
                <div className="font-medium text-foreground">
                  {identity?.username ?? "管理员"}
                </div>
                <div className="mt-0.5 text-[11px]">单管理员账户</div>
              </DropdownMenuLabel>
              <DropdownMenuSeparator />
              <DropdownMenuItem render={<Link href="/settings" />}>
                <Settings className="size-4" />
                系统设置
              </DropdownMenuItem>
              <DropdownMenuItem variant="destructive" onClick={logout}>
                <LogOut className="size-4" />
                退出登录
              </DropdownMenuItem>
            </DropdownMenuGroup>
          </DropdownMenuContent>
        </DropdownMenu>
      </div>
    </header>
  );
}
