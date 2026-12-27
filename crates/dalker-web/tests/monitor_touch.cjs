// Optional browser regression test. Run with playwright-core and Chrome installed:
// DALKER_PASSWORD=... node crates/dalker-web/tests/monitor_touch.cjs
// Start a local agent with --capture mock --mock-monitors 2 --bind 127.0.0.1:17671.
const { chromium } = require("playwright-core");
const assert = require("node:assert/strict");

async function check(browser, untimed) {
  const page = await browser.newPage({ ignoreHTTPSErrors: true });
  await page.addInitScript((untimed) => {
    if (untimed) delete HTMLVideoElement.prototype.requestVideoFrameCallback;
    window.buttons = [];
    const send = RTCDataChannel.prototype.send;
    RTCDataChannel.prototype.send = function (data) {
      if (typeof data === "string" && data.includes('"mouse_button"')) {
        window.buttons.push(JSON.parse(data));
      }
      return send.call(this, data);
    };
  }, untimed);
  await page.goto("https://127.0.0.1:17671");
  await page.fill("#login-password", process.env.DALKER_PASSWORD);
  await page.press("#login-password", "Enter");
  await page.waitForFunction(() => document.querySelector("video").videoWidth > 0);
  const confirm = page.locator("#confirm-monitor");
  if (untimed) await confirm.click();
  await page.waitForFunction(() => shownGeneration() !== null);
  const touch = type => page.evaluate(type => {
    const video = document.querySelector("video");
    const box = video.getBoundingClientRect();
    video.dispatchEvent(new PointerEvent(type, {
      pointerType: "touch", pointerId: 72, bubbles: true, cancelable: true,
      clientX: box.left + box.width / 2, clientY: box.top + box.height / 2,
    }));
  }, type);

  const first = await page.evaluate(() => shownGeneration());
  await touch("pointerdown");
  await page.evaluate(() => api("/api/monitor", { id: info.monitor === "mock-2" ? "mock-1" : "mock-2" }));
  await page.waitForFunction(first => shownGeneration() !== first, first);
  await page.waitForTimeout(untimed ? 1200 : 550);
  await touch("pointerup");
  if (untimed) {
    assert.equal(await page.evaluate(() => shownGeneration()), null);
    await touch("pointerdown");
    await touch("pointerup");
    await confirm.click();
  }
  assert.deepEqual(await page.evaluate(() => window.buttons), []);
  const next = await page.evaluate(() => shownGeneration());
  assert.ok(next > first);

  // The next gesture on the new monitor still works.
  await touch("pointerdown");
  await page.waitForTimeout(550);
  await touch("pointerup");
  assert.deepEqual(await page.evaluate(() => window.buttons.map(
    b => [b.button, b.down, b.generation]
  )), [["right", true, next], ["right", false, next]]);
  await page.close();
  console.log(untimed ? "Explicit confirmation passed" : "Timed switch passed");
}

(async () => {
  const browser = await chromium.launch({ channel: "chrome" });
  try {
    await check(browser, false);
    await check(browser, true);
  } finally {
    await browser.close();
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
