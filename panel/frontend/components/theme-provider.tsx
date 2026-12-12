"use client"

import * as React from "react"
import { ThemeProvider as NextThemesProvider, useTheme } from "next-themes"

export const paletteOptions = [
  { id: "slate", label: "石墨灰", swatch: "#475569" },
  { id: "ocean", label: "深海蓝", swatch: "#2563eb" },
  { id: "forest", label: "翠林绿", swatch: "#059669" },
  { id: "sunset", label: "落日橙", swatch: "#ea580c" },
  { id: "violet", label: "星云紫", swatch: "#7c3aed" },
] as const

export type PaletteId = (typeof paletteOptions)[number]["id"]

type PaletteContextValue = {
  palette: PaletteId
  setPalette: (palette: PaletteId) => void
}

const PaletteContext = React.createContext<PaletteContextValue | null>(null)
const PALETTE_STORAGE_KEY = "gitee-panel-palette"

function applyPalette(palette: PaletteId) {
  document.documentElement.dataset.palette = palette
}

function PaletteProvider({ children }: { children: React.ReactNode }) {
  const [palette, setPaletteState] = React.useState<PaletteId>("slate")

  React.useEffect(() => {
    const stored = window.localStorage.getItem(PALETTE_STORAGE_KEY)
    const next = paletteOptions.some((item) => item.id === stored)
      ? (stored as PaletteId)
      : "slate"
    setPaletteState(next)
    applyPalette(next)
  }, [])

  const setPalette = React.useCallback((next: PaletteId) => {
    setPaletteState(next)
    window.localStorage.setItem(PALETTE_STORAGE_KEY, next)
    applyPalette(next)
  }, [])

  return (
    <PaletteContext.Provider value={{ palette, setPalette }}>
      {children}
    </PaletteContext.Provider>
  )
}

export function usePalette() {
  const context = React.useContext(PaletteContext)
  if (!context) {
    throw new Error("usePalette must be used within ThemeProvider")
  }
  return context
}

function ThemeProvider({
  children,
  ...props
}: React.ComponentProps<typeof NextThemesProvider>) {
  return (
    <NextThemesProvider
      attribute="class"
      defaultTheme="system"
      enableSystem
      disableTransitionOnChange
      {...props}
    >
      <ThemeHotkey />
      <PaletteProvider>{children}</PaletteProvider>
    </NextThemesProvider>
  )
}

function isTypingTarget(target: EventTarget | null) {
  if (!(target instanceof HTMLElement)) {
    return false
  }

  return (
    target.isContentEditable ||
    target.tagName === "INPUT" ||
    target.tagName === "TEXTAREA" ||
    target.tagName === "SELECT"
  )
}

function ThemeHotkey() {
  const { resolvedTheme, setTheme } = useTheme()

  React.useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (event.defaultPrevented || event.repeat) {
        return
      }

      if (event.metaKey || event.ctrlKey || event.altKey) {
        return
      }

      if (event.key.toLowerCase() !== "d") {
        return
      }

      if (isTypingTarget(event.target)) {
        return
      }

      setTheme(resolvedTheme === "dark" ? "light" : "dark")
    }

    window.addEventListener("keydown", onKeyDown)

    return () => {
      window.removeEventListener("keydown", onKeyDown)
    }
  }, [resolvedTheme, setTheme])

  return null
}

export { ThemeProvider }
