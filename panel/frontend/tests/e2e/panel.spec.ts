import { expect, test } from "@playwright/test"

// 这些用例需要一个运行中的 panel 与已种子的数据源；默认地址
// http://127.0.0.1:3000，可用 PANEL_BASE_URL 覆盖。真实扫描用例还依赖
// PANEL_E2E_GITEE_TOKEN，未配置时在用例内自动跳过。
test.use({ permissions: ["clipboard-read", "clipboard-write"] })

const password = process.env.PANEL_E2E_PASSWORD ?? "LocalPanel-2026!"
const giteeToken = process.env.PANEL_E2E_GITEE_TOKEN ?? ""
const baseURL = process.env.PANEL_BASE_URL ?? "http://127.0.0.1:3000"
const seededRunId = "e2e-history-real"

async function expectHeading(
  page: import("@playwright/test").Page,
  name: string
) {
  await expect(page.getByRole("heading", { level: 1, name })).toBeVisible()
}

test("登录失败显示中文错误并停留在登录页", async ({ browser }) => {
  const context = await browser.newContext({
    baseURL,
    storageState: { cookies: [], origins: [] },
  })
  const page = await context.newPage()
  try {
    await page.goto("/login")
    await page.getByLabel("用户名").fill("admin")
    await page.getByLabel("密码").fill("wrong-password")
    const responsePromise = page.waitForResponse(
      (response) =>
        response.url().includes("/api/auth/login") &&
        response.request().method() === "POST"
    )
    await page.getByRole("button", { name: "进入控制台" }).click()
    const response = await responsePromise
    expect(response.status()).toBe(401)
    await expect(page.getByText("用户名或密码错误")).toBeVisible()
    await expect(page).toHaveURL(/\/login$/)
  } finally {
    await context.close()
  }
})

test("五套主题与浅色深色模式可切换并持久化", async ({ page }) => {
  await page.goto("/")
  await expectHeading(page, "仪表盘")
  await page.getByTestId("theme-menu-trigger").click()
  await page.getByRole("menuitem", { name: "深色模式" }).click()
  await expect(page.locator("html")).toHaveClass(/dark/)

  await page.getByTestId("theme-menu-trigger").click()
  await page.getByRole("menuitem", { name: "深海蓝" }).click()
  await expect(page.locator("html")).toHaveAttribute("data-palette", "ocean")

  await page.reload()
  await expect(page.locator("html")).toHaveClass(/dark/)
  await expect(page.locator("html")).toHaveAttribute("data-palette", "ocean")

  await page.getByTestId("theme-menu-trigger").click()
  await page.getByRole("menuitem", { name: "浅色模式" }).click()
  await page.getByTestId("theme-menu-trigger").click()
  await page.getByRole("menuitem", { name: "石墨灰" }).click()
  await expect(page.locator("html")).not.toHaveClass(/dark/)
  await expect(page.locator("html")).toHaveAttribute("data-palette", "slate")
})

test("主导航可进入全部页面且标题为中文", async ({ page }) => {
  await page.goto("/")
  const routes: [string, string][] = [
    ["扫描任务", "扫描任务"],
    ["命中结果", "命中结果"],
    ["仓库", "仓库资产"],
    ["覆盖分析", "覆盖分析"],
    ["关键词引擎", "关键词引擎"],
    ["Key 验证", "Key 验证"],
    ["设置", "设置"],
    ["审计日志", "审计日志"],
    ["仪表盘", "仪表盘"],
  ]
  for (const [linkName, heading] of routes) {
    await page
      .locator("aside")
      .getByRole("link", { name: linkName, exact: true })
      .first()
      .click()
    await expectHeading(page, heading)
  }
})

test.describe("移动端导航", () => {
  test.use({ viewport: { width: 390, height: 844 } })

  test("移动端 Sheet 导航可用", async ({ page }) => {
    await page.goto("/")
    await page.getByRole("button", { name: "打开导航" }).click()
    const sheet = page.locator('[data-slot="sheet-content"]')
    await expect(
      sheet.getByRole("link", { name: "扫描任务", exact: true })
    ).toBeVisible()
    await sheet.getByRole("link", { name: "扫描任务", exact: true }).click()
    await expect(page).toHaveURL(/\/runs$/)
    await expectHeading(page, "扫描任务")
  })
})

test("设置页保存默认值和 Gitee Token", async ({ page }) => {
  await page.goto("/settings")
  await expectHeading(page, "设置")
  await page.getByTestId("default-max-repos").fill("37")
  await page.getByTestId("default-head-workers").fill("6")
  await expect(page.getByTestId("validation-timeout")).toHaveValue("6")
  await expect(page.getByTestId("validation-concurrency")).toHaveValue("8")
  const saveDefaults = page.waitForResponse(
    (response) =>
      response.url().endsWith("/api/settings") &&
      response.request().method() === "PUT"
  )
  await page.getByTestId("save-scan-defaults").click()
  expect((await saveDefaults).ok()).toBeTruthy()

  await expect(page.getByText("定时扫描", { exact: true })).toBeVisible()
  await page.getByTestId("schedule-interval").fill("45")
  const saveSchedule = page.waitForResponse(
    (response) =>
      response.url().endsWith("/api/schedule") &&
      response.request().method() === "PUT"
  )
  await page.getByTestId("save-schedule").click()
  expect((await saveSchedule).ok()).toBeTruthy()

  await expect(page.getByText("Key 复验计划", { exact: true })).toBeVisible()
  await page.getByTestId("revalidation-interval").fill("12")
  const saveRevalidation = page.waitForResponse(
    (response) =>
      response.url().endsWith("/api/revalidation") &&
      response.request().method() === "PUT"
  )
  await page.getByTestId("save-revalidation").click()
  expect((await saveRevalidation).ok()).toBeTruthy()

  if (giteeToken) {
    await page.getByTestId("gitee-token-input").fill(giteeToken)
    const saveToken = page.waitForResponse(
      (response) =>
        response.url().endsWith("/api/settings") &&
        response.request().method() === "PUT"
    )
    await page.getByTestId("save-settings").click()
    expect((await saveToken).ok()).toBeTruthy()
    await expect(page.getByText(/Token 更新时间/)).toBeVisible()
  }
})

test("运行中任务详情通过实时流更新扫描进度", async ({ page }) => {
  await page.goto("/runs")
  await expectHeading(page, "扫描任务")
  await expect(page.locator("tbody tr").first()).toBeVisible()
  const runningRow = page
    .locator("tbody tr")
    .filter({ hasText: "运行中" })
    .first()
  test.skip((await runningRow.count()) === 0, "当前没有运行中的扫描任务")
  await runningRow.getByRole("link").first().click()
  await expectHeading(page, "任务详情")
  await expect(page.getByText("扫描进度")).toBeVisible()
  await expect(page.getByText("实时", { exact: true }).first()).toBeVisible()
  const progressLine = page.getByText(/已完成 \d+ \/ 目标 \d+/).first()
  await expect(progressLine).toBeVisible()
  const before = await progressLine.textContent()
  await expect
    .poll(async () => progressLine.textContent(), { timeout: 8_000 })
    .not.toBe(before)
})

test("运行中任务详情耗时每秒递增", async ({ page }) => {
  await page.goto("/runs")
  await expectHeading(page, "扫描任务")
  await expect(page.locator("tbody tr").first()).toBeVisible()
  const runningRow = page
    .locator("tbody tr")
    .filter({ hasText: "运行中" })
    .first()
  test.skip((await runningRow.count()) === 0, "当前没有运行中的扫描任务")
  await runningRow.getByRole("link").first().click()
  await expectHeading(page, "任务详情")

  const duration = page
    .getByText("耗时", { exact: true })
    .locator("..")
    .locator("dd")
  await expect(duration).toBeVisible()
  const before = (await duration.textContent())?.trim()
  expect(before && before !== "—").toBeTruthy()
  await page.waitForTimeout(2_100)
  const after = (await duration.textContent())?.trim()
  expect(after).not.toBe(before)
})

test("完整历史模式会自动把 HEAD 方式归一到浅克隆，不再阻止扫描", async ({
  page,
}) => {
  await page.goto("/runs")
  await page.getByTestId("new-scan-trigger").click()
  await expect(page.getByText("新建扫描任务")).toBeVisible()
  await page.getByTestId("scan-preset-fast").click()
  await expect(page.getByTestId("head-mode-trigger")).toContainText(
    "Gitee API（更快）"
  )
  await page.getByTestId("scan-mode-trigger").click()
  await page.getByText("完整 Git 历史", { exact: true }).last().click()
  await expect(page.getByTestId("scan-mode-trigger")).toContainText(
    "完整 Git 历史"
  )
  await expect(page.getByTestId("head-mode-trigger")).toContainText(
    "浅克隆 + Kingfisher"
  )
})

test("全局实时流连接后，设置变更会实时刷新审计页", async ({ page }) => {
  await page.goto("/audit")
  await expectHeading(page, "审计日志")
  await expect(page.getByText("实时", { exact: true })).toBeVisible()
  const totalText = page.getByText(/共 \d+ 条审计事件/)
  const before = Number((await totalText.textContent())?.match(/\d+/)?.[0] ?? 0)

  const settingsPage = await page.context().newPage()
  try {
    await settingsPage.goto("/settings")
    await settingsPage.getByTestId("default-max-repos").fill("41")
    const response = settingsPage.waitForResponse(
      (item) =>
        item.url().endsWith("/api/settings") &&
        item.request().method() === "PUT"
    )
    await settingsPage.getByTestId("save-scan-defaults").click()
    expect((await response).ok()).toBeTruthy()
  } finally {
    await settingsPage.close()
  }

  await expect
    .poll(
      async () =>
        Number((await totalText.textContent())?.match(/\d+/)?.[0] ?? 0),
      { timeout: 15_000 }
    )
    .toBeGreaterThan(before)
})

test("关键词引擎展示全量词库、实时词库并支持用户客制化", async ({ page }) => {
  await page.goto("/keywords")
  await expectHeading(page, "关键词引擎")
  await expect(page.getByText("引擎词库", { exact: true })).toBeVisible()
  await expect(page.getByText(/当前引擎 \d+ 条/)).toBeVisible({
    timeout: 20_000,
  })

  const snapshotText = page.getByText(/引擎快照：/)
  await expect(snapshotText).toBeVisible()
  const before = await snapshotText.textContent()
  if ((await page.getByText("运行中", { exact: true }).count()) > 0) {
    await expect
      .poll(async () => snapshotText.textContent(), { timeout: 10_000 })
      .not.toBe(before)
  }

  await page.getByRole("tab", { name: "全量词库" }).click()
  await expect(page.getByText("引擎自带全量词库")).toBeVisible()
  await expect(page.getByText("硬厂商 / 产品词")).toBeVisible()
  await expect(page.getByText("通用 AI 术语")).toBeVisible()
  await expect(page.getByText("文件名变异簇")).toBeVisible()
  await expect(page.getByText(/可执行种子查询/)).toBeVisible()

  await page.getByRole("tab", { name: "客制化" }).click()
  await expect(page.getByText("参与关键词引擎")).toBeVisible()
  await expect(page.getByText("一键策略")).toBeVisible()
  await expect(page.getByText("常用词包（一键加入）")).toBeVisible()
  await expect(
    page.getByPlaceholder("输入后回车，例如 deepseek 代理")
  ).toBeVisible()
  await expect(page.getByPlaceholder("例如 api、key、部署")).toBeVisible()
  await page.getByText("高级编辑：批量文本、数值策略、质量权重").click()
  await expect(page.getByLabel("自定义种子词（一行一个）")).toBeVisible()
  await expect(page.getByLabel("禁用查询词（一行一个）")).toBeVisible()
  await page.getByRole("button", { name: "激进扩量" }).click()
  await expect(page.getByText("有未保存修改")).toBeVisible()
  await page.getByRole("button", { name: "恢复当前生效值" }).click()
  await page.getByRole("button", { name: "OpenAI / Claude" }).click()
  await expect(
    page.getByText("openai api key", { exact: true }).first()
  ).toBeVisible()
  await page.getByRole("button", { name: "恢复当前生效值" }).click()
  const save = page.waitForResponse(
    (response) =>
      response.url().endsWith("/api/keywords/config") &&
      response.request().method() === "PUT"
  )
  await page.getByRole("button", { name: "保存关键词配置" }).click()
  expect((await save).ok()).toBeTruthy()
  await expect(
    page.getByText("关键词配置已保存，并通知当前运行任务热加载")
  ).toBeVisible()
})

test("假 Key 默认隐藏且可通过 Key 判定筛选显示", async ({ page }) => {
  await page.goto("/findings")
  await expectHeading(page, "命中结果")
  for (const header of [
    "Key 判定",
    "处置",
    "厂商",
    "Key（脱敏）",
    "额度",
    "来源仓库",
    "来源文件",
    "发现时间",
  ]) {
    await expect(page.getByRole("columnheader", { name: header })).toBeVisible()
  }
  const maxKeyCellWidth = await page
    .locator("tbody tr td:nth-child(4)")
    .evaluateAll((cells) =>
      Math.max(0, ...cells.map((cell) => cell.getBoundingClientRect().width))
    )
  expect(maxKeyCellWidth).toBeLessThan(420)
  await expect(page.getByText("假 Key", { exact: true })).toHaveCount(0)
  const outcomeResponse = page.waitForResponse(
    (response) =>
      response.url().includes("/api/findings") &&
      response.url().includes("outcome=fake")
  )
  await page.getByTestId("finding-outcome-filter").click()
  await page.getByText("假 Key", { exact: true }).last().click()
  expect((await outcomeResponse).ok()).toBeTruthy()
  await expect(page.getByText("假 Key", { exact: true }).first()).toBeVisible()
})

test("命中详情可手动验证，列表支持多选批量处置", async ({ page }) => {
  await page.goto("/findings")
  await page.getByPlaceholder("搜索仓库、Key、路径、指纹…").fill("sk-7bd")
  await page.getByRole("button", { name: "搜索", exact: true }).click()
  const row = page.locator("tbody tr").filter({ hasText: "sk-7bd" }).first()
  await expect(row).toBeVisible()
  await row.click()
  await expect(page.getByText("手动验证", { exact: true })).toBeVisible()
  await page.getByRole("button", { name: "立即手动验证" }).click()
  await expect(page.getByText("手动验证成功")).toBeVisible({ timeout: 30_000 })
  await page.keyboard.press("Escape")

  await page.getByPlaceholder("搜索仓库、Key、路径、指纹…").fill("")
  await page.getByRole("button", { name: "搜索", exact: true }).click()
  const checkboxes = page.locator("tbody input[type=checkbox]")
  await expect(checkboxes.first()).toBeVisible()
  await checkboxes.nth(0).check()
  await checkboxes.nth(1).check()
  await expect(page.getByText(/已选 2 条/)).toBeVisible()
  await page.getByRole("button", { name: "标记已处理" }).click()
  await expect(page.getByText(/已更新 2 条处置状态/)).toBeVisible()
})

test.describe.serial("真实扫描与业务闭环", () => {
  let headRunId = ""

  test("通过表单启动真实 HEAD 扫描，查看事件与下载", async ({ page }) => {
    test.skip(!giteeToken, "需要 PANEL_E2E_GITEE_TOKEN 才能启动真实 Gitee 扫描")
    await page.goto("/runs")
    await page.getByTestId("new-scan-trigger").click()
    await expect(page.getByText("新建扫描任务")).toBeVisible()
    await page.getByTestId("scan-preset-safe").click()
    // 0.3.0 起发现通道只有关键词引擎，“只扫描手工仓库”开关已下线；
    // 手工仓库输入仍作为显式扫描目标保留。
    await page.getByTestId("manual-repos").fill("ar1anc1a/invoice-audit")

    await page.getByTestId("scan-tab-advanced").click()
    await page.getByText("HEAD 扫描", { exact: true }).click()
    await page.getByTestId("advanced-max-files-switch").click()
    await page.getByTestId("advanced-max-files-value").fill("300")

    await page.getByTestId("scan-tab-basic").click()
    await page.getByTestId("head-mode-trigger").click()
    await page.getByText("Gitee API（更快）").last().click()

    const createResponse = page.waitForResponse(
      (response) =>
        response.url().endsWith("/api/runs") &&
        response.request().method() === "POST"
    )
    await page.getByTestId("start-scan").click()
    const response = await createResponse
    expect(response.ok()).toBeTruthy()
    const requestBody = response.request().postDataJSON() as {
      repos: string[]
      head_mode: string
      advanced_args: string[]
    }
    expect(requestBody.repos).toEqual(["ar1anc1a/invoice-audit"])
    expect(requestBody.head_mode).toBe("api")
    expect(requestBody.advanced_args).toContain("--max-files")

    const run = (await response.json()) as { id: string }
    headRunId = run.id
    await page.waitForURL(new RegExp(`/runs/${headRunId}$`))
    await page.getByRole("tab", { name: "实时事件" }).click()
    await expect(page.getByText(/流水线启动/).first()).toBeVisible({
      timeout: 30_000,
    })
    await expect(page.getByText("已完成").first()).toBeVisible({
      timeout: 180_000,
    })

    await page.getByRole("tab", { name: "下载" }).click()
    const downloadPromise = page.waitForEvent("download")
    await page.getByText("候选明细", { exact: true }).click()
    const download = await downloadPromise
    expect(download.suggestedFilename()).toBe("candidates.csv")
  })

  test("任务重试后删除新任务", async ({ page }) => {
    test.skip(!headRunId, "依赖前一个真实扫描任务")
    await page.goto(`/runs/${headRunId}`)
    const retryResponse = page.waitForResponse(
      (response) =>
        response.url().endsWith(`/api/runs/${headRunId}/retry`) &&
        response.request().method() === "POST"
    )
    await page.getByRole("button", { name: "重试", exact: true }).click()
    const retryBody = (await (await retryResponse).json()) as { id: string }
    await expect(page).toHaveURL(new RegExp(`/runs/${retryBody.id}$`))
    await expect
      .poll(
        async () => {
          const response = await page.request.get(`/api/runs/${retryBody.id}`)
          return (await response.json()).status as string
        },
        { timeout: 180_000 }
      )
      .toBe("completed")
    await page.reload()
    await page.getByRole("button", { name: "删除", exact: true }).click()
    await page.getByRole("button", { name: "确认删除" }).click()
    await expect(page).toHaveURL(/\/runs$/)
  })

  test("命中详情展示完整来源、额度、复制、状态和导出", async ({ page }) => {
    await page.goto("/findings")
    await expectHeading(page, "命中结果")
    await page
      .getByPlaceholder("搜索仓库、Key、路径、指纹…")
      .fill("ar1anc1a/invoice-audit")
    await page.getByRole("button", { name: "搜索", exact: true }).click()
    const row = page
      .locator("tbody tr")
      .filter({ hasText: "ar1anc1a/invoice-audit" })
      .first()
    await expect(row).toBeVisible()
    await row.click()
    await expect(page.getByText(/命中详情/)).toBeVisible()
    await expect(page.getByText("来源信息")).toBeVisible()
    await expect(page.getByText("有效性与额度")).toBeVisible()

    const repoLink = page.getByRole("link", {
      name: /ar1anc1a\/invoice-audit/,
    })
    await expect(repoLink.first()).toHaveAttribute(
      "href",
      /gitee\.com\/ar1anc1a\/invoice-audit/
    )
    const fileLink = page.getByRole("link", { name: /mineruApi\.py:11/ })
    await expect(fileLink).toHaveAttribute(
      "href",
      /\/blob\/.+\/mineruApi\.py#L11/
    )

    await page.getByRole("button", { name: "复制原 Key" }).click()
    await expect(page.getByText("原始 Key 已复制")).toBeVisible()

    await page.getByTestId("finding-state-trigger").click()
    const stateResponse = page.waitForResponse(
      (response) =>
        /\/api\/findings\/\d+\/state$/.test(response.url()) &&
        response.request().method() === "PUT"
    )
    await page.getByText("已处理", { exact: true }).last().click()
    expect((await stateResponse).ok()).toBeTruthy()
    await expect(page.getByText("处理状态已更新")).toBeVisible()
    await page.keyboard.press("Escape")

    const maskedDownload = page.waitForEvent("download")
    await page.getByText("导出脱敏 CSV", { exact: true }).click()
    expect((await maskedDownload).suggestedFilename()).toBe(
      "findings-masked.csv"
    )

    await page.getByText("导出原始 CSV", { exact: true }).click()
    await expect(page.getByText("导出原始 Key？")).toBeVisible()
    const rawDownload = page.waitForEvent("download")
    await page.getByRole("button", { name: "确认导出" }).click()
    expect((await rawDownload).suggestedFilename()).toBe("findings-raw.csv")
  })

  test("命中与验证列表支持筛选和默认排序", async ({ page }) => {
    await page.goto("/findings")
    await expect(page.getByTestId("finding-sort")).toContainText(
      "有效优先 · 额度最高"
    )
    await expect(page.getByTestId("finding-dedupe")).toContainText(
      "按 Key 去重"
    )
    await expect(page.getByTestId("finding-quota-filter")).toBeVisible()

    const quotaResponse = page.waitForResponse(
      (response) =>
        response.url().includes("/api/findings") &&
        response.url().includes("quota_status=QUOTA_OK")
    )
    await page.getByTestId("finding-quota-filter").click()
    await page.getByText("额度查询成功", { exact: true }).last().click()
    expect((await quotaResponse).ok()).toBeTruthy()

    const sortResponse = page.waitForResponse(
      (response) =>
        response.url().includes("/api/findings") &&
        response.url().includes("sort=quota") &&
        response.url().includes("quota_status=QUOTA_OK")
    )
    await page.getByTestId("finding-sort").click()
    await page.getByText("额度从高到低", { exact: true }).last().click()
    const quotaBody = (await (await quotaResponse).json()) as {
      items: { quota_status: string }[]
    }
    expect((await sortResponse).ok()).toBeTruthy()

    const occurrencesResponse = page.waitForResponse(
      (response) =>
        response.url().includes("/api/findings") &&
        response.url().includes("dedupe=occurrence")
    )
    await page.getByTestId("finding-dedupe").click()
    await page.getByText("全部出现位置", { exact: true }).last().click()
    expect((await occurrencesResponse).ok()).toBeTruthy()
    expect(
      quotaBody.items.every((item) => item.quota_status === "QUOTA_OK")
    ).toBe(true)

    await page.goto("/validations")
    await expect(page.getByTestId("validation-sort")).toContainText(
      "有效优先 · 额度最高"
    )
    await expect(page.getByTestId("validation-dedupe")).toContainText(
      "按 Key 去重"
    )
    const validationsResponse = page.waitForResponse(
      (response) =>
        response.url().includes("/api/validations") &&
        response.url().includes("sort=quota")
    )
    await page.getByTestId("validation-sort").click()
    await page.getByText("额度从高到低", { exact: true }).last().click()
    const validations = (await (await validationsResponse).json()) as {
      total: number
    }
    expect(validations.total).toBeGreaterThan(0)

    const validationOccurrences = page.waitForResponse(
      (response) =>
        response.url().includes("/api/validations") &&
        response.url().includes("dedupe=occurrence")
    )
    await page.getByTestId("validation-dedupe").click()
    await page.getByText("全部验证记录", { exact: true }).last().click()
    expect((await validationOccurrences).ok()).toBeTruthy()
  })

  test("手动验证只提供额度或自动模型两种方式", async ({ page }) => {
    await page.goto("/findings")
    await page
      .getByPlaceholder("搜索仓库、Key、路径、指纹…")
      .fill("luoyuehuayu/eduagent")
    await page.getByRole("button", { name: "搜索", exact: true }).click()
    const row = page
      .locator("tbody tr")
      .filter({ hasText: "luoyuehuayu/eduagent" })
      .first()
    await expect(row).toBeVisible()
    await row.click()
    await expect(page.getByText("手动验证", { exact: true })).toBeVisible()
    await expect(page.getByTestId("finding-manual-mode")).toContainText(
      "额度验证"
    )
    await page.getByTestId("finding-manual-mode").click()
    await expect(
      page.getByText("模型验证", { exact: true }).last()
    ).toBeVisible()
    await expect(page.getByLabel("模型（可选）")).toHaveCount(0)
    await page.getByText("额度验证", { exact: true }).last().click()

    const responsePromise = page.waitForResponse(
      (response) =>
        /\/api\/findings\/\d+\/validate$/.test(response.url()) &&
        response.request().method() === "POST"
    )
    await page.getByTestId("finding-manual-run").click()
    const response = await responsePromise
    expect(response.ok()).toBeTruthy()
    const body = (await response.json()) as {
      manual: { method: string; status: string }
    }
    expect(body.manual.method).toBe("manual_quota")
    expect(body.manual.status).toBe("VALID")
    await expect(page.getByText(/HTTP 请求明细/).last()).toBeVisible()
  })

  test("仓库、覆盖、关键词、验证、审计页面有数据并打开详情", async ({
    page,
  }) => {
    await page.goto("/repositories")
    await expectHeading(page, "仓库资产")
    await page
      .getByPlaceholder("搜索 owner/repo…")
      .fill("ar1anc1a/invoice-audit")
    await page.getByRole("button", { name: "搜索", exact: true }).click()
    const repoRow = page
      .locator("tbody tr")
      .filter({ hasText: "ar1anc1a/invoice-audit" })
      .first()
    await expect(repoRow).toBeVisible()
    await repoRow.click()
    await expect(page.getByText("仓库详情")).toBeVisible()
    await page.keyboard.press("Escape")

    await page.goto("/coverage")
    await expectHeading(page, "覆盖分析")
    await expect(page.getByText("覆盖模式")).toBeVisible()
    await expect(page.getByText("实时扫描覆盖")).toBeVisible()
    await expect(page.getByText(/已发现 \d+ · 已完成 \d+/)).toBeVisible()

    await page.goto("/keywords")
    await expectHeading(page, "关键词引擎")
    await expect(page.getByText("动态反馈说明")).toBeVisible()

    await page.goto("/validations")
    await expectHeading(page, "Key 验证")
    await page.getByPlaceholder("搜索厂商、端点、错误…").fill("MinerU")
    await page.getByRole("button", { name: "搜索", exact: true }).click()
    const validationRow = page
      .locator("tbody tr")
      .filter({ hasText: "MinerU" })
      .first()
    await expect(validationRow).toBeVisible()
    await validationRow.click()
    await expect(page.getByText("验证详情")).toBeVisible()
    await expect(page.getByText("额度信息", { exact: true })).toBeVisible()

    await page.goto("/audit")
    await expectHeading(page, "审计日志")
    await page.getByPlaceholder("搜索目标、IP、客户端…").fill("admin")
    await page.getByRole("button", { name: "搜索" }).click()
    await expect(
      page.locator("tbody tr").filter({ hasText: "登录" }).first()
    ).toBeVisible()
  })

  test("最终清除 Gitee Token", async ({ page }) => {
    test.skip(!giteeToken, "未配置真实 Gitee token")
    await page.goto("/settings")
    await expectHeading(page, "设置")
    await page.getByTestId("clear-token").click()
    await expect(page.getByText("清除 Gitee Token？")).toBeVisible()
    await page.getByRole("button", { name: "确认清除" }).click()
    await expect(page.getByText("未设置")).toBeVisible()
  })
})
