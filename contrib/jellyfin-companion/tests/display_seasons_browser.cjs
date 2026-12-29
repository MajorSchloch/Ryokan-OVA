const assert = require('node:assert/strict');
const path = require('node:path');
const f = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
const { chromium } = require(f.playwright);

async function check(browser) {
    const page = await browser.newPage({ viewport: { width: 1152, height: 720 }, hasTouch: true });
    page.setDefaultTimeout(15000);
    await page.goto(f.base + '/web/');
    await page.locator('#txtManualName').fill('SeasonViewer');
    await page.locator('#txtManualPassword').fill(f.password);
    await page.getByRole('button', { name: 'Sign In', exact: true }).click();
    await page.waitForURL('**/home');
    await page.goto(f.base + '/web/#/details?id=' + f.season);
    await page.locator('.ryokan-availability').filter({ hasText: 'Season 3 · 1 of 6 episodes available' }).waitFor();
    if (f.output) await page.screenshot({ path: path.join(f.output, 'Third-season.png') });
    await page.goto(f.base + '/web/#/details?id=' + f.item);
    await page.locator('#itemDetailPage:not(.hide):has(.btnPlaystate[data-id="' + f.item + '"]) .btnPlay:visible').first().click();
    await page.locator('.ryokan-compact-title').filter({ hasText: 'North - S3:E1' }).waitFor();
    const nativeTitle = page.locator('.videoOsd-appBar > p');
    assert.match(await nativeTitle.textContent(), /North - S2:E1/);
    await page.setViewportSize({ width: 360, height: 740 });
    await page.mouse.move(225, 325, { steps: 6 });
    const code = page.locator('.ryokan-mobile-title b');
    await code.waitFor();
    assert.equal(await code.innerText(), 'S3:E1');
    if (f.output) await page.screenshot({ path: path.join(f.output, 'Mobile-season.png') });
    // A late response cannot relabel a different series that shares this slot.
    await nativeTitle.evaluate(el => { el.firstChild.nodeValue = 'Another - S2:E1'; });
    await page.waitForFunction(() => document.querySelector('.ryokan-mobile-title b')?.textContent === 'S2:E1');
}

(async () => {
    const browser = await chromium.launch();
    try { await check(browser); } finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
