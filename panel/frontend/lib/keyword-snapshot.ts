import type {
  KeywordConfig,
  KeywordSnapshot,
  KeywordSnapshotItem,
} from "./types"

type JsonObject = Record<string, unknown>

function numberValue(value: unknown, fallback = 0): number {
  return typeof value === "number" && Number.isFinite(value) ? value : fallback
}

function stringValue(value: unknown, fallback = ""): string {
  return typeof value === "string" ? value : fallback
}

function qualityScore(
  stat: JsonObject,
  quality: Record<string, number>,
): number {
  const runs = numberValue(stat.runs)
  const hits = numberValue(stat.hits)
  const scans = numberValue(stat.scans)
  const survivors = numberValue(stat.survivors)
  const validated = numberValue(stat.validated)
  const valid = numberValue(stat.valid)
  const highValue = numberValue(stat.high_value)
  if (runs === 0) return 0.5
  const raw = hits / runs
  const survivorRate = survivors / Math.max(scans, 1)
  const base = quality.base ?? 0.2
  const survivorWeight = quality.survivor ?? 0.8
  if (validated === 0) {
    return raw * (base + survivorWeight * survivorRate)
  }
  const validRate = valid / validated
  const highValueRate = highValue / validated
  const capability = valid > 0 ? 1 : quality.no_valid_capability ?? 0.35
  return (
    raw *
    (base +
      survivorWeight * survivorRate +
      (quality.valid ?? 2) * validRate +
      (quality.high_value ?? 20) * highValueRate) *
    capability
  )
}

function itemStatus(
  query: string,
  stat: JsonObject,
  config: KeywordConfig,
): string {
  if (
    config.disabled_queries?.some(
      (disabled) => disabled.toLowerCase() === query.toLowerCase(),
    )
  ) {
    return "disabled"
  }
  if (numberValue(stat.cooldown) > 0) return "cooldown"
  if (numberValue(stat.runs) === 0) return "unused"
  if (numberValue(stat.hits) === 0) return "barren"
  return "active"
}

/**
 * The discovery engine persists `{queries: string[], stats: {[query]: ...}}`.
 * The panel contract is `{summary, queries: object[]}`. Accept both so an
 * active run cannot blank or crash the dashboard while the engine is writing
 * its older Python-compatible state file.
 */
export function normalizeKeywordSnapshot(
  snapshot: KeywordSnapshot | null,
  config: KeywordConfig,
): KeywordSnapshot | null {
  if (!snapshot) return null
  const raw = snapshot as unknown as JsonObject
  const rawQueries = raw.queries
  if (!Array.isArray(rawQueries)) return null

  if (
    rawQueries.length > 0 &&
    rawQueries.every(
      (item) =>
        item &&
        typeof item === "object" &&
        typeof (item as JsonObject).query === "string" &&
        typeof (item as JsonObject).score === "number",
    )
  ) {
    return snapshot
  }

  const stats =
    raw.stats && typeof raw.stats === "object"
      ? (raw.stats as Record<string, JsonObject>)
      : {}
  const metadata =
    raw.query_meta && typeof raw.query_meta === "object"
      ? (raw.query_meta as Record<string, JsonObject>)
      : {}
  const quality = config.quality ?? {}
  let active = 0
  let custom = 0
  let totalHits = 0
  let totalRuns = 0
  let totalSurvivors = 0
  let totalValid = 0
  let seen = 0
  let barren = 0
  let cooldown = 0
  let disabled = 0

  const queries: KeywordSnapshotItem[] = rawQueries.flatMap((value) => {
    if (typeof value !== "string" || !value.trim()) return []
    const query = value.trim()
    const stat = stats[query] ?? {}
    const meta = metadata[query] ?? {}
    const status = itemStatus(query, stat, config)
    const source = stringValue(meta.source, "builtin")
    const runs = numberValue(stat.runs)
    const hits = numberValue(stat.hits)
    const survivors = numberValue(stat.survivors)
    const valid = numberValue(stat.valid)
    if (runs > 0) seen += 1
    if (source === "custom") custom += 1
    totalHits += hits
    totalRuns += runs
    totalSurvivors += survivors
    totalValid += valid
    if (status === "active") active += 1
    if (status === "barren") barren += 1
    if (status === "cooldown") cooldown += 1
    if (status === "disabled") disabled += 1
    return [
      {
        query,
        score: qualityScore(stat, quality),
        runs,
        hits,
        scans: numberValue(stat.scans),
        survivors,
        validated: numberValue(stat.validated),
        valid,
        high_value: numberValue(stat.high_value),
        cooldown: numberValue(stat.cooldown),
        last_hit: stringValue(stat.last_hit),
        recent: Array.isArray(stat.recent)
          ? stat.recent.map((entry) => numberValue(entry))
          : [],
        status,
        source,
      },
    ]
  })

  const generation = numberValue(raw.generation)
  const replenishRounds = numberValue(raw.replenish_rounds_used)
  const stalledRounds = numberValue(raw.stalled_rounds)
  const terminalReason = stringValue(raw.terminal_reason)
  const history = Array.isArray(raw.replenish_history)
    ? (raw.replenish_history as JsonObject[])
    : []

  return {
    summary: {
      queries: queries.length,
      active,
      custom,
      total_hits: totalHits,
      total_runs: totalRuns,
      total_survivors: totalSurvivors,
      total_valid: totalValid,
      seen_queries: seen,
      barren,
      cooldown,
      low_quality: 0,
      disabled,
      generation,
      replenish_rounds: replenishRounds,
      stalled_rounds: stalledRounds,
      terminal_reason: terminalReason,
    },
    queries,
    config: {},
    cursor: numberValue(raw.cursor),
    replenishment: {
      generation,
      rounds_used: replenishRounds,
      rounds_limit: config.replenish_rounds,
      stalled_rounds: stalledRounds,
      terminal_reason: terminalReason,
      window_generation: numberValue(raw.window_generation),
      history,
    },
  }
}
