"use client"

import { useEffect, useRef, useState } from "react"

import { formatDuration, formatElapsedSeconds } from "@/lib/labels"
import type { Run } from "@/lib/types"

type DurationRun = Pick<
  Run,
  "id" | "status" | "started_at" | "finished_at" | "server_now" | "elapsed_s"
>

const activeStatuses = new Set(["queued", "running", "stopping"])

export function LiveDuration({
  run,
  className,
}: {
  run: DurationRun
  className?: string
}) {
  const active = activeStatuses.has(run.status) && !run.finished_at
  const [now, setNow] = useState(() => Date.now())
  const anchor = useRef({
    clientMs: Date.now(),
    elapsedS: run.elapsed_s ?? null,
    serverNow: run.server_now,
  })

  useEffect(() => {
    anchor.current = {
      clientMs: Date.now(),
      elapsedS: run.elapsed_s ?? null,
      serverNow: run.server_now,
    }
    setNow(Date.now())
    if (!active) return
    const timer = window.setInterval(() => setNow(Date.now()), 1_000)
    return () => window.clearInterval(timer)
  }, [
    active,
    run.elapsed_s,
    run.id,
    run.server_now,
    run.started_at,
    run.finished_at,
  ])

  const sameSnapshot =
    anchor.current.elapsedS === (run.elapsed_s ?? null) &&
    anchor.current.serverNow === run.server_now
  const elapsed =
    active && typeof run.elapsed_s === "number"
      ? run.elapsed_s +
        (sameSnapshot ? Math.max(0, now - anchor.current.clientMs) / 1_000 : 0)
      : null
  const text =
    elapsed === null
      ? formatDuration(run.started_at, run.finished_at)
      : formatElapsedSeconds(elapsed)

  return <span className={className}>{text}</span>
}
