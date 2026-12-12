import { expect, test } from "@playwright/test"

test("运行详情耗时在无 SSE 更新时仍每秒递增", async ({ page }) => {
  const started = new Date(Date.now() - 4_000).toISOString()
  const run = {
    id: "run-live",
    status: "running",
    params: {
      scan_mode: "head",
      discovery_mode: "keyword",
      repos: [],
      advanced_args: [],
      max_repos: 10,
      since_days: 7,
      head_workers: 4,
      history_workers: 2,
      fetch_workers: 6,
      range_id_batch: 300,
      range_id_workers: 8,
      range_top_id: 0,
      range_bottom_id: 0,
    },
    summary: {},
    progress: {
      discovered: 1,
      completed: 0,
      max_repos: 10,
      discovery_stage: "detail",
      discovery_query: "openai api key",
      discovery_requests: 9,
      discovery_hits: 14,
      updated_at: new Date().toISOString(),
    },
    run_dir: "",
    out_dir: "",
    state_db: "",
    pid: 123,
    exit_code: null,
    error: "",
    created_at: started,
    started_at: started,
    finished_at: null,
    server_now: new Date().toISOString(),
    elapsed_s: 4,
    files: [],
  }

  await page.route("**/*", (route) => {
    const url = route.request().url()
    if (url.includes("/api/auth/me")) {
      return route.fulfill({
        json: { id: 1, username: "admin", last_login_at: null },
      })
    }
    if (url.includes("/api/runs/run-live")) {
      return route.fulfill({ json: run })
    }
    if (url.includes("/api/events/stream")) {
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream; charset=utf-8" },
        body: 'event: ready\ndata: {"status":"connected"}\n\n',
      })
    }
    return route.continue()
  })

  await page.goto("/runs/run-live")
  await expect(
    page.getByRole("heading", { level: 1, name: "任务详情" })
  ).toBeVisible()
  const duration = page
    .getByText("耗时", { exact: true })
    .locator("..")
    .locator("dd")
  const before = (await duration.textContent())?.trim()
  expect(before && before !== "—").toBeTruthy()
  await page.waitForTimeout(2_100)
  const after = (await duration.textContent())?.trim()
  expect(after).not.toBe(before)
})
