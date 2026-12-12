import assert from "node:assert/strict"
import { test } from "node:test"

import { normalizeKeywordSnapshot } from "../lib/keyword-snapshot.ts"

const config = {
  custom_queries: [],
  custom_suffixes: [],
  disabled_queries: ["disabled query"],
  batch_size: 8,
  explore_ratio: 0.3,
  barren_rounds: 2,
  low_quality_rate: 0.03,
  cooldown_rounds: 8,
  auto_replenish: true,
  replenish_rounds: 20,
  replenish_batch: 16,
  max_queries: 5000,
  max_stalled_rounds: 3,
  context_mining: true,
  window_widening: false,
  widen_step_days: 30,
  max_since_days: 365,
  target_aware_replenish: true,
  target_replenish_step: 50,
  target_replenish_hard_rounds: 1000,
  target_replenish_query_step: 10000,
  target_replenish_hard_queries: 100000,
  quality: {
    base: 0.2,
    survivor: 0.8,
    valid: 2,
    high_value: 20,
    no_valid_capability: 0.35,
  },
}

test("raw engine state is projected into the panel snapshot contract", () => {
  const normalized = normalizeKeywordSnapshot(
    {
      queries: ["openai api key", "unused query", "disabled query"],
      stats: {
        "openai api key": {
          runs: 2,
          hits: 9,
          scans: 3,
          survivors: 2,
          validated: 1,
          valid: 1,
          high_value: 0,
          cooldown: 0,
          last_hit: "2026-12-07 09:35:00",
          recent: [4, 5],
        },
        "disabled query": {
          runs: 1,
          hits: 0,
          recent: [0],
        },
      },
      query_meta: {
        "openai api key": { source: "builtin", pack: "builtin", generation: 0 },
        "unused query": { source: "custom", pack: "custom", generation: 0 },
      },
      cursor: 2,
      generation: 3,
      replenish_rounds_used: 1,
      stalled_rounds: 0,
      terminal_reason: "",
      window_generation: 0,
      replenish_history: [],
    } as never,
    config as never,
  )

  assert.ok(normalized)
  assert.equal(normalized.summary.queries, 3)
  assert.equal(normalized.summary.active, 1)
  assert.equal(normalized.summary.custom, 1)
  assert.equal(normalized.summary.total_hits, 9)
  assert.equal(normalized.summary.total_runs, 3)
  assert.equal(normalized.summary.total_survivors, 2)
  assert.equal(normalized.summary.total_valid, 1)
  assert.equal(normalized.summary.disabled, 1)
  assert.equal(normalized.queries[0].query, "openai api key")
  assert.equal(normalized.queries[0].status, "active")
  assert.equal(normalized.queries[0].source, "builtin")
  assert.equal(typeof normalized.queries[0].score, "number")
  assert.equal(normalized.queries[1].status, "unused")
  assert.equal(normalized.queries[1].source, "custom")
  assert.equal(normalized.queries[2].status, "disabled")
  assert.equal(normalized.replenishment?.rounds_used, 1)
  assert.equal(normalized.replenishment?.rounds_limit, 20)
})

test("already normalized snapshots pass through unchanged", () => {
  const normalized = {
    summary: { queries: 1 },
    queries: [
      {
        query: "openai",
        score: 0.5,
        runs: 0,
        hits: 0,
        scans: 0,
        survivors: 0,
        validated: 0,
        valid: 0,
        high_value: 0,
        cooldown: 0,
        last_hit: "",
        recent: [],
        status: "unused",
        source: "builtin",
      },
    ],
    config: {},
    cursor: 0,
  }
  assert.equal(
    normalizeKeywordSnapshot(normalized as never, config as never),
    normalized,
  )
})
