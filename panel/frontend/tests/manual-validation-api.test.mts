import assert from "node:assert/strict"
import { afterEach, beforeEach, test } from "node:test"

import { ApiError, api } from "../lib/api.ts"

type FetchCall = {
  input: string
  init?: RequestInit
}

const CSRF = "csrf-" + "test"
const TOKEN = "fresh-" + "csrf"
const calls: FetchCall[] = []
let originalFetch: typeof globalThis.fetch

beforeEach(() => {
  calls.length = 0
  originalFetch = globalThis.fetch
  ;(globalThis as { document?: { cookie: string } }).document = {
    cookie: "panel_" + "csrf=" + CSRF,
  }
})

afterEach(() => {
  globalThis.fetch = originalFetch
  delete (globalThis as { document?: { cookie: string } }).document
})

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { "content-type": "application/json" },
  })
}

test("manual validation posts the backend ManualValidationRequest contract", async () => {
  globalThis.fetch = async (input, init) => {
    calls.push({ input: String(input), init })
    return jsonResponse({
      finding: { id: 7 },
      manual: { status: "VALID", method: "manual_quota" },
    })
  }

  await api.manualValidateFinding(7, {
    mode: "quota",
    endpoint: "",
    api_key: "",
    headers: { "X-Test": "1" },
    routes: ["https://api.example.test/v1/models"],
  })

  assert.equal(calls.length, 1)
  assert.equal(calls[0].input, "/api/findings/7/validate")
  assert.equal(calls[0].init?.method, "POST")
  assert.equal(calls[0].init?.credentials, "include")
  assert.deepEqual(JSON.parse(String(calls[0].init?.body)), {
    mode: "quota",
    endpoint: "",
    api_key: "",
    headers: { "X-Test": "1" },
    routes: ["https://api.example.test/v1/models"],
  })
  assert.equal(new Headers(calls[0].init?.headers).get("X-CSRF-Token"), CSRF)
})

test("manual validation bootstraps CSRF instead of sending a bodyless 403", async () => {
  ;(globalThis as { document: { cookie: string } }).document.cookie = ""
  globalThis.fetch = async (input, init) => {
    calls.push({ input: String(input), init })
    if (String(input) === "/api/auth/csrf") {
      ;(globalThis as { document: { cookie: string } }).document.cookie = CSRF
      return jsonResponse({ csrf_token: TOKEN })
    }
    return jsonResponse({
      finding: { id: 7 },
      manual: { status: "VALID", method: "manual_quota" },
    })
  }

  await api.manualValidateFinding(7, {
    mode: "all",
    endpoint: "",
    api_key: "",
    headers: {},
    routes: [],
  })

  assert.deepEqual(
    calls.map((call) => call.input),
    ["/api/auth/csrf", "/api/findings/7/validate"]
  )
  assert.equal(new Headers(calls[1].init?.headers).get("X-CSRF-Token"), TOKEN)
})

test("manual validation surfaces object-shaped 504 details", async () => {
  globalThis.fetch = async () =>
    jsonResponse(
      {
        detail: {
          group_id: 12,
          message: "manual validation timed out",
        },
      },
      504
    )

  await assert.rejects(
    () =>
      api.manualValidateFinding(7, {
        mode: "all",
        endpoint: "",
        api_key: "",
        headers: {},
        routes: [],
      }),
    (error: unknown) =>
      error instanceof ApiError &&
      error.status === 504 &&
      error.message === "手动验证超时，请稍后重试"
  )
})
