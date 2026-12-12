import { expect, test, type Page } from "@playwright/test"

const runId = "run-live"

function runPayload(status: string) {
  const now = new Date().toISOString()
  return {
    id: runId,
    status,
    params: {
      scan_mode: "head",
      discovery_mode: "keyword",
      max_repos: 2,
      since_days: 7,
      created_after: "",
      created_before: "",
      max_stars: 0,
      max_forks: 0,
      min_stars: 0,
      min_forks: 0,
      keyword_only: true,
      queries: [],
      keyword_config: null,
      manual_only: false,
      range_top_id: 0,
      range_cursor: 0,
      range_bottom_id: 0,
      range_id_batch: 300,
      range_id_workers: 4,
      range_boundary_guard: 0,
      range_direction: "asc",
      range_catalog_db: "",
      repos: [],
      validate_findings: true,
      head_mode: "api",
      head_workers: 4,
      history_workers: 2,
      fetch_workers: 6,
      kingfisher_bin: "",
      coverage_db: "",
      skip_covered_head: true,
      rescan_updated: true,
      head_refresh: "on-push",
      history_refresh: "incremental",
      legacy_coverage: "verify",
      coverage_strict_sha: true,
      advanced_args: [],
    },
    summary: {
      summary: { repos_scanned: 0, raw_candidates: 0, survivors: 0 },
      coverage: {},
      keyword_engine: {},
    },
    progress: {
      max_repos: 2,
      discovered: 2,
      started: 0,
      completed: 0,
      failed: 0,
      raw_candidates: 0,
      fake_candidates: 0,
      survivors: 0,
      validation_pending: 0,
      validation_checking: 0,
      validation_done: 0,
      current_repo: "legacy/old",
      discovery_stage: "query",
      discovery_query: "openai api key",
      discovery_queries: 4,
      discovery_queries_run: 1,
      discovery_requests: 2,
      discovery_hits: 2,
      updated_at: now,
      finished: false,
    },
    run_dir: "",
    out_dir: "",
    state_db: "",
    pid: 123,
    exit_code: null,
    error: "",
    created_at: now,
    started_at: now,
    finished_at: status === "running" ? null : now,
    server_now: now,
    elapsed_s: 4,
    files: ["events.jsonl", "report.json"],
  }
}

const repositoryRows = [
  {
    repo: "acme/one",
    repo_id: 101,
    web_url: "https://gitee.com/acme/one",
    status: "queued",
    stage: "queued",
    source: "keyword",
    discovery_query: "openai api key",
    created_at: "2026-01-01T00:00:00Z",
    stars: 12,
    forks: 3,
    branch: "",
    discovered_at: new Date(Date.now() - 4_000).toISOString(),
    started_at: "",
    finished_at: "",
    duration_s: 0,
    raw: 0,
    fake: 0,
    survivors: 0,
    unique: 0,
    error: "",
    skip_reason: "",
    cleanup_state: "",
    last_event_seq: 1,
  },
  {
    repo: "beta/two",
    repo_id: 202,
    web_url: "https://gitee.com/beta/two",
    status: "done",
    stage: "partial",
    scan_status: "partial",
    partial_reasons: ["byte budget exhausted"],
    source: "keyword",
    discovery_query: "gitee api token",
    created_at: "2026-02-01T00:00:00Z",
    stars: 90,
    forks: 8,
    branch: "main",
    discovered_at: new Date(Date.now() - 8_000).toISOString(),
    started_at: new Date(Date.now() - 7_000).toISOString(),
    finished_at: new Date(Date.now() - 2_000).toISOString(),
    duration_s: 5,
    raw: 4,
    fake: 1,
    survivors: 3,
    unique: 2,
    retry_count: 2,
    cleanup_ms: 8,
    files_scanned: 15,
    bytes_scanned: 2048,
    error: "",
    skip_reason: "",
    cleanup_state: "done",
    last_event_seq: 4,
  },
]

const bulkRows = Array.from({ length: 100 }, (_, index) => ({
  ...repositoryRows[1],
  repo: `bulk/repo-${index}`,
  repo_id: 1000 + index,
  web_url: `https://gitee.com/bulk/repo-${index}`,
  status: index === 0 ? "scanning" : "done",
  stage: index === 0 ? "head" : "done",
  cleanup_state: index === 0 ? "pending" : "done",
  last_event_seq: 100 + index,
}))

const scanningBeta = {
  ...repositoryRows[1],
  status: "scanning",
  stage: "head",
  scan_status: "running",
  cleanup_state: "pending",
}

async function mockRunDetail(
  page: Page,
  status = "running",
  failRepositories = false,
  largeTotal = false,
  fiveHundred = false,
  emptyRepositories = false,
  preserveScanning = false
) {
  await page.addInitScript(() => {
    const streams: MockEventSource[] = []

    class MockEventSource extends EventTarget {
      url: string
      readyState = 0
      onopen: ((event: Event) => void) | null = null
      onerror: ((event: Event) => void) | null = null
      onmessage: ((event: MessageEvent) => void) | null = null

      constructor(url: string | URL) {
        super()
        this.url = String(url)
        streams.push(this)
        window.setTimeout(() => {
          this.readyState = 1
          const event = new Event("open")
          this.onopen?.call(this, event)
          this.dispatchEvent(event)
        }, 0)
      }

      close() {
        this.readyState = 2
      }
    }

    Object.defineProperty(window, "EventSource", {
      configurable: true,
      writable: true,
      value: MockEventSource,
    })
    Object.assign(window, {
      __emitRunEvent: (
        name: string,
        payload: Record<string, unknown>,
        id: number
      ) => {
        for (const source of streams) {
          if (!source.url.includes("/api/runs/")) continue
          source.dispatchEvent(
            new MessageEvent(name, {
              data: JSON.stringify(payload),
              lastEventId: String(id),
            })
          )
        }
      },
      __runEventStreams: () =>
        streams.filter((source) => source.url.includes("/api/runs/")).length,
      __runEventUrls: () =>
        streams
          .filter((source) => source.url.includes("/api/runs/"))
          .map((source) => source.url),
    })
  })

  await page.route("**/*", async (route) => {
    const url = new URL(route.request().url())
    if (url.pathname === "/api/auth/me") {
      return route.fulfill({
        json: { id: 1, username: "admin", last_login_at: null },
      })
    }
    if (url.pathname === `/api/runs/${runId}/repositories`) {
      if (failRepositories) {
        return route.fulfill({
          status: 500,
          json: { detail: "repository snapshot failed" },
        })
      }
      const query = (url.searchParams.get("query") ?? "").toLowerCase()
      const state = url.searchParams.get("state") ?? "all"
      const requestedPage = Number(url.searchParams.get("page") ?? 1)
      const filtered = repositoryRows.filter(
        (row) =>
          (state === "all" || row.status === state) &&
          (!query ||
            [row.repo, row.source, row.discovery_query]
              .join(" ")
              .toLowerCase()
              .includes(query))
      )
      const items = largeTotal
        ? requestedPage > 1
          ? [repositoryRows[1]]
          : [repositoryRows[0]]
        : fiveHundred
          ? bulkRows
          : emptyRepositories
            ? []
            : preserveScanning && !query
              ? [repositoryRows[0], scanningBeta]
              : filtered
      return route.fulfill({
        json: {
          items,
          total: largeTotal
            ? 150
            : fiveHundred
              ? 500
              : emptyRepositories
                ? 0
                : preserveScanning && !query
                  ? 2
                  : filtered.length,
          page: requestedPage,
          page_size: Number(url.searchParams.get("page_size") ?? 100),
          last_seq: 100,
          last_event_id: 4,
        },
      })
    }
    if (url.pathname === `/api/runs/${runId}`) {
      return route.fulfill({ json: runPayload(status) })
    }
    if (url.pathname.endsWith("/events/stream")) {
      return route.fulfill({
        status: 200,
        headers: { "Content-Type": "text/event-stream; charset=utf-8" },
        body: ": mock event stream\n\n",
      })
    }
    return route.continue()
  })
}

test("默认展示逐仓库实时流水并合并 SSE 状态", async ({ page }) => {
  await mockRunDetail(page)
  await page.goto(`/runs/${runId}`)

  await expect(
    page.getByRole("heading", { level: 1, name: "任务详情" })
  ).toBeVisible()
  await expect(page.getByText("逐仓库实时流水")).toBeVisible()
  const row = page.getByTestId("repo-row-acme-one")
  await expect(row).toBeVisible()
  await expect(
    row.locator("td").nth(1).getByText("排队中", { exact: true })
  ).toBeVisible()
  await expect(page.getByText("legacy/old")).toHaveCount(0)
  await expect
    .poll(() =>
      page.evaluate(() =>
        (
          window as unknown as {
            __runEventStreams: () => number
          }
        ).__runEventStreams()
      )
    )
    .toBeGreaterThan(0)
  const firstStreamUrl = await page.evaluate(
    () =>
      (
        window as unknown as {
          __runEventUrls: () => string[]
        }
      ).__runEventUrls()[0] ?? ""
  )
  expect(firstStreamUrl).toContain("after_id=4")
  expect(firstStreamUrl).not.toContain("after_id=100")

  await page.evaluate(() => {
    ;(
      window as unknown as {
        __emitRunEvent: (
          name: string,
          payload: Record<string, unknown>,
          id: number
        ) => void
      }
    ).__emitRunEvent(
      "repo_scan_start",
      {
        repo: "acme/one",
        branch: "main",
        scan_scope: "head",
        ts: new Date().toISOString(),
      },
      10
    )
  })
  await expect(row.getByText("扫描中", { exact: true })).toBeVisible()
  await expect(page.getByText(/正在扫描 acme\/one/).first()).toBeVisible()

  const durationCell = row.locator("td").nth(8)
  const before = (await durationCell.textContent())?.trim()
  await page.waitForTimeout(1_200)
  const after = (await durationCell.textContent())?.trim()
  expect(after).not.toBe(before)

  await page.evaluate(() => {
    const emit = (
      window as unknown as {
        __emitRunEvent: (
          name: string,
          payload: Record<string, unknown>,
          id: number
        ) => void
      }
    ).__emitRunEvent
    emit(
      "repo_scan_done",
      {
        repo: "acme/one",
        raw: 2,
        fake: 1,
        survivors: 1,
        unique: 1,
        duration_s: 1.2,
        cleanup_state: "pending",
        ts: new Date().toISOString(),
      },
      11
    )
    emit(
      "repo_cleanup_done",
      {
        repo: "acme/one",
        residual: false,
        duration_ms: 12,
        ts: new Date().toISOString(),
      },
      12
    )
  })
  await expect(row.getByText("已完成", { exact: true })).toBeVisible()
  await expect(row.getByText("已清理", { exact: true })).toBeVisible()

  const findingTs = new Date().toISOString()
  await page.evaluate((ts) => {
    ;(
      window as unknown as {
        __emitRunEvent: (
          name: string,
          payload: Record<string, unknown>,
          id: number
        ) => void
      }
    ).__emitRunEvent(
      "finding",
      { repo: "acme/one", provider: "openai", ts },
      13
    )
  }, findingTs)
  await expect(page.getByTestId("repo-last-event")).toHaveAttribute(
    "data-event-at",
    findingTs
  )

  await page.getByTestId("repo-filter-query").fill("beta")
  const betaRow = page.getByTestId("repo-row-beta-two")
  await expect(betaRow).toBeVisible()
  await expect(betaRow.getByText("15 文件")).toBeVisible()
  await expect(betaRow.getByText("重试 2")).toBeVisible()
  await expect(betaRow.getByText("清理 8 ms")).toBeVisible()
  await expect(betaRow.getByText("部分扫描", { exact: true })).toBeVisible()
  await expect(betaRow.getByText(/byte budget exhausted/)).toBeVisible()
  await expect(page.getByTestId("repo-row-acme-one")).toHaveCount(0)

  const expand = page.getByRole("button", { name: /展开 beta\/two 详情/ })
  await expand.focus()
  await page.keyboard.press("Enter")
  await expect(page.getByText("最近事件序号")).toBeVisible()

  await page.getByRole("tab", { name: "下载" }).click()
  await expect(
    page.getByText("安全脱敏下载修复中", { exact: false })
  ).toBeVisible()
  await expect(
    page.locator(
      'a[href*="/download/events.jsonl"], a[href*="/download/candidates.csv"], a[href*="/download/report.json"], a[href*="/download/report.md"], a[href*="/download/validation.json"]'
    )
  ).toHaveCount(0)
})

test("已结束任务显示历史快照而不是实时", async ({ page }) => {
  await mockRunDetail(page, "stopped")
  await page.goto(`/runs/${runId}`)

  await expect(page.getByTestId("repo-live-state")).toContainText("历史快照")
  await expect(
    page.getByRole("main").getByText("实时", { exact: true })
  ).toHaveCount(0)
  await expect(page.getByText(/legacy\/old（旧数据回退）/)).toHaveCount(0)
  await expect(
    page.getByRole("progressbar", { name: "扫描总进度" })
  ).toBeVisible()
})

test("移动端仓库表在容器内水平滚动", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 })
  await mockRunDetail(page, "stopped")
  await page.goto(`/runs/${runId}`)

  await expect(page.getByTestId("repo-row-beta-two")).toBeVisible()
  const container = page.locator('[data-slot="table-container"]')
  await expect(container).toBeVisible()
  await container.scrollIntoViewIfNeeded()
  const metrics = await container.evaluate((element) => {
    element.scrollLeft = 40
    return {
      scrollLeft: element.scrollLeft,
      scrollWidth: element.scrollWidth,
      clientWidth: element.clientWidth,
    }
  })
  expect(metrics.scrollLeft).toBeGreaterThan(0)
  expect(metrics.scrollWidth).toBeGreaterThan(metrics.clientWidth)
})

test("partial 任务显示 100% 与中性缺口说明", async ({ page }) => {
  await mockRunDetail(page, "partial")
  await page.goto(`/runs/${runId}`)

  await expect(
    page.getByRole("progressbar", { name: "扫描总进度" })
  ).toHaveAttribute("aria-valuenow", "100")
  await expect(page.getByText(/非失败状态.*结果摘要/)).toBeVisible()
})

test("仓库接口失败显示错误而不是空态", async ({ page }) => {
  await mockRunDetail(page, "stopped", true)
  await page.goto(`/runs/${runId}`)

  await expect(page.getByText("数据加载失败")).toBeVisible()
  await expect(page.getByText("还没有仓库流水")).toHaveCount(0)
})

test("第二页不叠加来自其他页的实时仓库行", async ({ page }) => {
  await mockRunDetail(page, "running", false, true)
  await page.goto(`/runs/${runId}`)

  await expect(page.getByTestId("repo-row-acme-one")).toBeVisible()
  await page.getByRole("button", { name: "下一页" }).click()
  await expect(page.getByTestId("repo-row-beta-two")).toBeVisible()

  await page.evaluate(() => {
    const emit = (
      window as unknown as {
        __emitRunEvent: (
          name: string,
          payload: Record<string, unknown>,
          id: number
        ) => void
      }
    ).__emitRunEvent
    const ts = new Date().toISOString()
    emit("repo_discovered", { repo: "gamma/three", ts }, 30)
    emit("repo_scan_start", { repo: "gamma/three", branch: "main", ts }, 31)
  })

  await page.waitForTimeout(900)
  await expect(page.getByTestId("repo-row-gamma-three")).toHaveCount(0)
  await expect(page.getByText(/共 150 条/)).toBeVisible()
  await expect(page.getByText(/正在扫描 gamma\/three/).first()).toBeVisible()
})

test("暂停跟随后不再按实时状态重排行", async ({ page }) => {
  await mockRunDetail(page, "running")
  await page.goto(`/runs/${runId}`)

  const acme = page.getByTestId("repo-row-acme-one")
  const beta = page.getByTestId("repo-row-beta-two")
  const gamma = page.getByTestId("repo-row-gamma-three")
  await expect(acme).toBeVisible()
  await expect(beta).toBeVisible()
  await page.getByRole("button", { name: "暂停跟随" }).click()

  await page.evaluate(() => {
    ;(
      window as unknown as {
        __emitRunEvent: (
          name: string,
          payload: Record<string, unknown>,
          id: number
        ) => void
      }
    ).__emitRunEvent(
      "repo_discovered",
      { repo: "gamma/three", ts: new Date().toISOString() },
      40
    )
    ;(
      window as unknown as {
        __emitRunEvent: (
          name: string,
          payload: Record<string, unknown>,
          id: number
        ) => void
      }
    ).__emitRunEvent(
      "repo_scan_start",
      { repo: "gamma/three", branch: "main", ts: new Date().toISOString() },
      41
    )
  })
  await page.waitForTimeout(400)

  const acmeTop = (await acme.boundingBox())?.y ?? 0
  const betaTop = (await beta.boundingBox())?.y ?? 0
  const gammaTop = (await gamma.boundingBox())?.y ?? 0
  expect(acmeTop).toBeLessThan(betaTop)
  expect(gammaTop).toBeGreaterThan(betaTop)

  await page.getByRole("button", { name: "恢复跟随" }).click()
  await page.waitForTimeout(250)
  const resumedAcmeTop = (await acme.boundingBox())?.y ?? 0
  const resumedGammaTop = (await gamma.boundingBox())?.y ?? 0
  expect(resumedGammaTop).toBeLessThan(resumedAcmeTop)
})

test("500 仓首页最多渲染 100 行并显示服务端总数", async ({ page }) => {
  await mockRunDetail(page, "running", false, false, true)
  await page.goto(`/runs/${runId}`)

  await expect(page.getByText(/共 500 条/)).toBeVisible()
  await expect(page.locator('[data-testid^="repo-row-"]')).toHaveCount(100)
})

test("结束任务无快照时不显示正在扫描", async ({ page }) => {
  await mockRunDetail(page, "stopped", false, false, false, true)
  await page.goto(`/runs/${runId}`)

  await expect(page.getByText(/正在扫描/)).toHaveCount(0)
  await expect(page.getByText(/旧数据回退/)).toHaveCount(0)
  await expect(page.getByText("还没有仓库流水")).toBeVisible()
})

test("筛选后顶部仍保留完整 scanning 集合", async ({ page }) => {
  await mockRunDetail(page, "running", false, false, false, false, true)
  await page.goto(`/runs/${runId}`)

  await expect(page.getByText(/正在扫描 beta\/two/).first()).toBeVisible()
  await page.getByTestId("repo-filter-query").fill("acme")
  await expect(page.getByTestId("repo-row-acme-one")).toBeVisible()
  await expect(page.getByTestId("repo-row-beta-two")).toHaveCount(0)
  await expect(page.getByText(/正在扫描 beta\/two/).first()).toBeVisible()
})
