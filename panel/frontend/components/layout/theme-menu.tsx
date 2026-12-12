"use client";

import { Check, Monitor, Moon, Palette, Sun } from "lucide-react";
import { useTheme } from "next-themes";
import { useEffect, useState } from "react";

import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuGroup,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Button } from "@/components/ui/button";
import {
  paletteOptions,
  usePalette,
  type PaletteId,
} from "@/components/theme-provider";
import { cn } from "@/lib/utils";

const modeOptions = [
  { id: "light", label: "浅色模式", icon: Sun },
  { id: "dark", label: "深色模式", icon: Moon },
  { id: "system", label: "跟随系统", icon: Monitor },
] as const;

export function ThemeMenu() {
  const { theme, resolvedTheme, setTheme } = useTheme();
  const { palette, setPalette } = usePalette();
  const [mounted, setMounted] = useState(false);

  useEffect(() => setMounted(true), []);

  const currentMode = mounted ? theme ?? "system" : "system";
  const Icon =
    currentMode === "dark"
      ? Moon
      : currentMode === "light"
        ? Sun
        : Monitor;

  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        render={
          <Button
            variant="ghost"
            size="icon"
            aria-label="外观设置"
            title="外观设置"
            data-testid="theme-menu-trigger"
          />
        }
      >
        <Icon className="size-4" />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end" className="w-64 p-2">
        <DropdownMenuGroup>
          <DropdownMenuLabel>外观模式</DropdownMenuLabel>
          {modeOptions.map((option) => {
            const ModeIcon = option.icon;
            return (
              <DropdownMenuItem
                key={option.id}
                className="gap-2 py-2"
                onClick={() => setTheme(option.id)}
              >
                <ModeIcon className="size-4" />
                <span>{option.label}</span>
                {currentMode === option.id ? (
                  <Check className="ml-auto size-4 text-primary" />
                ) : null}
              </DropdownMenuItem>
            );
          })}
        </DropdownMenuGroup>
        <DropdownMenuSeparator />
        <DropdownMenuGroup>
          <DropdownMenuLabel className="flex items-center gap-2">
            <Palette className="size-3.5" />
            主题配色
            <span className="ml-auto font-normal">
              {resolvedTheme === "dark" ? "深色" : "浅色"}
            </span>
          </DropdownMenuLabel>
          {paletteOptions.map((option) => (
            <DropdownMenuItem
              key={option.id}
              className="gap-2 py-2"
              onClick={() => setPalette(option.id as PaletteId)}
            >
              <span
                className="size-4 rounded-full border border-black/10 shadow-sm dark:border-white/20"
                style={{ backgroundColor: option.swatch }}
              />
              <span>{option.label}</span>
              {palette === option.id ? (
                <Check className="ml-auto size-4 text-primary" />
              ) : null}
            </DropdownMenuItem>
          ))}
        </DropdownMenuGroup>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

export function ThemeModeBadge() {
  const { resolvedTheme } = useTheme();
  const { palette } = usePalette();
  const label = paletteOptions.find((item) => item.id === palette)?.label;
  return (
    <span className={cn("text-xs text-muted-foreground")}>
      {label} · {resolvedTheme === "dark" ? "深色" : "浅色"}
    </span>
  );
}
