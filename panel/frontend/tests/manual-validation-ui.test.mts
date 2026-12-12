import assert from "node:assert/strict"
import { readFile } from "node:fs/promises"
import { test } from "node:test"

import { findingOutcomeLabels } from "../lib/labels.ts"

async function source(relative: string) {
  return readFile(new URL(relative, import.meta.url), "utf8")
}

test("validation display statuses have user-facing labels", () => {
  for (const value of [
    "pending",
    "checking",
    "valid",
    "valid_no_quota",
    "invalid",
  ]) {
    assert.equal(typeof findingOutcomeLabels[value], "string")
  }
})

test("findings UI routes manual requests through the shared contract helper", async () => {
  const page = await source("../app/(panel)/findings/page.tsx")
  assert.match(page, /defaultManualEndpoint/)
  assert.match(page, /parseManualRoutes/)
  assert.match(page, /manualPhase/)
  assert.match(page, /bulkFeedback/)
  assert.doesNotMatch(page, /manualEndpoint\.trim\(\)/)
})

test("validation page filters and badges use the backend display_status projection", async () => {
  const page = await source("../app/(panel)/validations/page.tsx")
  assert.match(page, /display_status:\s*status === "all"/)
  assert.match(page, /findingOutcomeOptions/)
  assert.match(page, /selected\.display_status \|\| selected\.status/)
})

test("frontend manual validation routes still match the Rust router and request body", async () => {
  const api = await source("../lib/api.ts")
  const app = await source("../../../crates/akc-panel/src/app.rs")
  const findings = await source("../../../crates/akc-panel/src/findings.rs")

  assert.match(api, /\/api\/findings\/\$\{id\}\/validate/)
  assert.match(app, /"\/findings\/\{finding_id\}\/validate"/)
  assert.match(app, /post\(crate::findings::validate_finding\)/)

  for (const field of ["mode", "endpoint", "api_key", "headers", "routes"]) {
    assert.match(findings, new RegExp(`pub ${field}:`))
  }
})
