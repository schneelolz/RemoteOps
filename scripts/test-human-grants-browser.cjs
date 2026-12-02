// 用隔离 API 数据验证人工授权台账。指向本地运行的 Relay 管理前端。
const assert = require("node:assert/strict");
const path = require("node:path");
const fs = require("node:fs");
const { chromium } = require(
  process.env.REMOTEOPS_PLAYWRIGHT_MODULE || "playwright",
);
async function main() {
  const origin = new URL(process.argv[2]);
  if (!["localhost", "127.0.0.1"].includes(origin.hostname))
    throw new Error("请指定本地管理前端");
  const browser = await chromium.launch({
    headless: true,
    executablePath: process.env.REMOTEOPS_BROWSER_EXECUTABLE,
  });
  try {
    const page = await browser.newPage({
      viewport: { width: 1440, height: 900 },
      colorScheme: "dark",
    });
    page.setDefaultTimeout(6000);
    page.on("dialog", (d) => d.accept());
    const setup = {
      grant_id: "test-grant",
      client_name: "值班室电脑",
      state: "pending",
      expires_at: "2099-01-01T00:00:00Z",
      installation_id: null,
    };
    const device = {
      installation_id: "test-install",
      client_name: setup.client_name,
      device_until: "2000-01-01T00:00:00Z",
      last_seen: "2026-11-30T09:19:23Z",
      revoked: false,
    };
    let grants = [],
      devices = [];
    await page.route("**/api/**", async (route) => {
      const url = new URL(route.request().url()),
        suffix = url.pathname.slice("/api/admin/".length);
      let data;
      if (suffix === "session")
        data = { authenticated: true, username: "测试管理员" };
      else if (
        suffix === "human/setups" &&
        route.request().method() === "POST"
      ) {
        const body = route.request().postDataJSON();
        assert.equal(body.client_name, setup.client_name);
        assert.equal(body.device_until, null);
        grants = [setup];
        data = { setup_code: "本地测试用一次性授权串" };
      } else if (suffix === "human/setups") data = grants;
      else if (suffix === "human/clients") data = devices;
      else if (suffix === "human/clients/test-install/expiry") {
        device.device_until = route.request().postDataJSON().device_until;
        data = { success: true };
      } else if (suffix === "human/clients/test-install/revoke") {
        device.revoked = true;
        data = { success: true };
      } else data = ["overview", "identity"].includes(suffix) ? {} : [];
      await route.fulfill({ json: data });
    });
    await page.goto(new URL("/#/human", origin).href);
    await page.getByRole("button", { name: "生成授权串" }).click();
    const dialog = page.getByRole("dialog");
    await dialog.getByLabel("设备名称").fill(setup.client_name);
    await dialog.getByLabel("永不过期").check();
    await dialog.getByRole("button", { name: "生成授权串" }).click();
    await dialog.getByRole("button", { name: "收起并清除" }).click();
    assert.equal(await page.locator("textarea").count(), 0);
    const row = page.getByRole("row").filter({ hasText: setup.client_name });
    await row.getByText("待导入", { exact: true }).waitFor();
    setup.state = "redeemed";
    setup.installation_id = device.installation_id;
    devices = [device];
    await page.getByRole("button", { name: "刷新授权" }).click();
    await row.getByText("已到期", { exact: true }).waitFor();
    assert.equal(await row.count(), 1);
    await row.getByRole("button", { name: "修改期限 / 续期" }).click();
    await dialog.getByLabel("永不过期").check();
    await dialog.getByRole("button", { name: "保存期限" }).click();
    await row.getByText("永不过期").waitFor();
    for (const [name, width, height] of [
      ["desktop", 1440, 900],
      ["mobile", 390, 844],
    ]) {
      await page.setViewportSize({ width, height });
      assert(
        await page.evaluate(
          () => document.documentElement.scrollWidth <= window.innerWidth,
        ),
      );
      if (process.env.REMOTEOPS_BROWSER_ARTIFACTS) {
        fs.mkdirSync(process.env.REMOTEOPS_BROWSER_ARTIFACTS, {
          recursive: true,
        });
        await page.screenshot({
          path: path.join(
            process.env.REMOTEOPS_BROWSER_ARTIFACTS,
            "human-grants-" + name + ".png",
          ),
        });
      }
    }
    await row.getByRole("button", { name: "撤销设备" }).click();
    await row.getByText("已撤销", { exact: true }).waitFor();
    assert.equal(await row.getByRole("button").count(), 0);
    grants.push({
      ...setup,
      grant_id: "second-grant",
      state: "pending",
      installation_id: null,
    });
    await page.getByRole("button", { name: "刷新授权" }).click();
    await row.filter({ hasText: "待导入" }).waitFor();
    assert.equal(await row.count(), 2);
    assert.equal(await row.filter({ hasText: "已撤销" }).count(), 1);
    console.log("签发、关联、到期、续期、撤销、同名设备区分和两种视口检查通过");
  } finally {
    await browser.close();
  }
}
main().catch((e) => {
  console.error(e);
  process.exitCode = 1;
});
