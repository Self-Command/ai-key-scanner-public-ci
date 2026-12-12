import { defineConfig } from "@playwright/test"

const baseURL = process.env.PANEL_BASE_URL ?? "http://127.0.0.1:3000"

export default defineConfig({
  testDir: "./tests/e2e",
  fullyParallel: false,
  workers: 1,
  retries: 0,
  timeout: 240_000,
  expect: {
    timeout: 15_000,
  },
  globalTimeout: 15 * 60_000,
  reporter: [
    ["list"],
    ["html", { outputFolder: "playwright-report", open: "never" }],
  ],
  outputDir: "test-results",
  use: {
    baseURL,
    channel: "chrome",
    headless: true,
    viewport: { width: 1440, height: 1000 },
    locale: "zh-CN",
    timezoneId: "Asia/Shanghai",
    trace: "off",
    video: "off",
    screenshot: "only-on-failure",
    actionTimeout: 15_000,
  },
  projects: [
    {
      name: "auth-setup",
      testMatch: /auth\.setup\.ts/,
    },
    {
      name: "chromium",
      testMatch: /.*\.spec\.ts/,
      testIgnore:
        /live-duration\.spec\.ts|run-detail-live\.spec\.ts/,
      dependencies: ["auth-setup"],
      use: {
        storageState: ".auth/admin.json",
      },
    },
    {
      name: "run-detail-live",
      testMatch: /run-detail-live\.spec\.ts/,
      use: {
        baseURL,
        channel: "chrome",
        headless: true,
        viewport: { width: 1440, height: 1000 },
        locale: "zh-CN",
        timezoneId: "Asia/Shanghai",
      },
    },
    {
      name: "live-duration",
      testMatch: /live-duration\.spec\.ts/,
      use: {
        baseURL,
        channel: "chrome",
        headless: true,
        viewport: { width: 1440, height: 1000 },
        locale: "zh-CN",
        timezoneId: "Asia/Shanghai",
      },
    },
  ],
})
