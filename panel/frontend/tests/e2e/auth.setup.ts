import { expect, test as setup } from "@playwright/test";

const username = process.env.PANEL_E2E_USERNAME ?? "admin";
const password = process.env.PANEL_E2E_PASSWORD ?? "LocalPanel-2026!";

setup("管理员通过真实登录页建立会话", async ({ page }) => {
  await page.goto("/login");
  await expect(page.getByText("管理员登录", { exact: true })).toBeVisible();
  await page.getByLabel("用户名").fill(username);
  await page.getByLabel("密码").fill(password);
  await page.getByRole("button", { name: "进入控制台" }).click();
  await expect(page).toHaveURL(/\/$/);
  await expect(page.getByRole("heading", { level: 1, name: "仪表盘" })).toBeVisible();
  await page.context().storageState({ path: ".auth/admin.json" });
});
