import assert from "node:assert/strict"
import { test } from "node:test"

import {
  defaultManualEndpoint,
  manualEndpointError,
  parseManualRoutes,
} from "../lib/manual-validation.ts"

test("complete and quota modes leave route selection to the backend catalog", () => {
  const backendShaped = {
    name: "OpenAI",
    models_url: "https://api.openai.test/v1/models",
    chat_url: "https://api.openai.test/v1/chat/completions",
    quota_url: "https://api.openai.test/v1/user/balance",
    supported: true,
  }

  assert.equal(defaultManualEndpoint("all", backendShaped), "")
  assert.equal(defaultManualEndpoint("quota", backendShaped), "")
})

test("model mode only falls back to model URLs that the backend actually returns", () => {
  assert.equal(
    defaultManualEndpoint("models", {
      name: "OpenAI",
      models_url: "https://api.openai.test/v1/models",
    }),
    "https://api.openai.test/v1/models"
  )
  assert.equal(
    defaultManualEndpoint("models", { name: "Hugging Face", supported: false }),
    ""
  )
})

test("missing provider metadata can never produce an undefined endpoint", () => {
  assert.equal(defaultManualEndpoint("all", undefined), "")
  assert.equal(defaultManualEndpoint("quota", undefined), "")
  assert.equal(defaultManualEndpoint("models", undefined), "")
})

test("route overrides are trimmed and ignore blank entries", () => {
  assert.deepEqual(
    parseManualRoutes(
      " https://api.example.test/v1/models,\n\nhttps://api.example.test/v1/chat/completions "
    ),
    [
      "https://api.example.test/v1/models",
      "https://api.example.test/v1/chat/completions",
    ]
  )
})

test("manual endpoints must be absolute HTTP(S) URLs or empty", () => {
  assert.equal(manualEndpointError(""), null)
  assert.equal(manualEndpointError(" https://api.example.test/v1 "), null)
  assert.match(manualEndpointError("admin") ?? "", /http:\/\/ 或 https:\/\//)
  assert.match(manualEndpointError("ftp://example.test") ?? "", /http:\/\/ 或 https:\/\//)
})
