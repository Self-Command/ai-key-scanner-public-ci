"use client";

import { useEffect, useState } from "react";

import { AppSidebar } from "@/components/layout/app-sidebar";
import { Topbar } from "@/components/layout/topbar";
import { cn } from "@/lib/utils";

const STORAGE_KEY = "gitee-panel-sidebar-collapsed";

export function AppShell({ children }: { children: React.ReactNode }) {
  const [collapsed, setCollapsed] = useState(false);

  useEffect(() => {
    setCollapsed(window.localStorage.getItem(STORAGE_KEY) === "1");
  }, []);

  function toggleSidebar() {
    setCollapsed((current) => {
      const next = !current;
      window.localStorage.setItem(STORAGE_KEY, next ? "1" : "0");
      return next;
    });
  }

  return (
    <div className="min-h-svh">
      <aside
        className={cn(
          "fixed inset-y-0 left-0 z-40 hidden border-r bg-sidebar transition-[width] duration-200 md:block",
          collapsed ? "w-[72px]" : "w-[248px]",
        )}
      >
        <AppSidebar compact={collapsed} />
      </aside>
      <div
        className={cn(
          "transition-[padding] duration-200",
          collapsed ? "md:pl-[72px]" : "md:pl-[248px]",
        )}
      >
        <Topbar collapsed={collapsed} onToggleSidebar={toggleSidebar} />
        <main className="mx-auto w-full max-w-[1800px] px-4 py-4 md:px-6 md:py-6">
          {children}
        </main>
      </div>
    </div>
  );
}
