const assert = require('node:assert/strict');
const path = require('node:path');
const f = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
const { chromium } = require(f.playwright);

async function check(browser) {
    const page = await browser.newPage({ viewport: { width: 1152, height: 648 } });
    page.setDefaultTimeout(12000);
    const requests = [];
    page.on('request', request => {
        if (request.url().includes('/RyokanCompanion/Counter/')) requests.push(request.method());
    });
    await page.goto(f.base + '/web/');
    await page.locator('#txtManualName').fill('CounterViewer');
    await page.locator('#txtManualPassword').fill(f.password);
    await page.getByRole('button', { name: 'Sign In', exact: true }).click();
    await page.waitForURL('**/home');
    const counter = page.locator('.ryokan-counter');
    const visible = () => counter.evaluate(el => {
        const r = el.getBoundingClientRect();
        return r.width > 0 && r.bottom > 0 && r.right <= innerWidth && r.left >= 0 &&
            el.checkVisibility({ opacityProperty: true, visibilityProperty: true });
    });
    async function play(id) {
        await page.goto(f.base + '/web/#/details?id=' + id);
        await page.locator('#itemDetailPage:not(.hide):has(.btnPlaystate[data-id="' + id + '"]) .btnPlay:visible').first().click();
        await page.waitForFunction(() => document.querySelector('video')?.currentTime > 2);
        await page.mouse.move(260, 310, { steps: 10 });
        await page.waitForTimeout(350);
    }
    await play(f.item);
    if (f.output) await page.screenshot({ path: path.join(f.output, 'Player-counter.png') });
    assert.equal(await counter.innerText(), '7 left this season');
    assert.equal(await counter.getAttribute('aria-label'), 'Episode 5 of 12 · 7 left this season');
    assert.equal(await counter.locator('i').count(), 12);
    assert.ok(await visible());
    await page.waitForTimeout(6200);
    assert.ok(!await visible());
    await page.mouse.move(700, 300, { steps: 10 });
    await page.waitForTimeout(420);
    assert.ok(await visible());
    assert.deepEqual(requests, ['GET']);
    await page.setViewportSize({ width: 390, height: 740 });
    await page.mouse.move(225, 325, { steps: 6 });
    await page.waitForTimeout(420);
    if (f.output) await page.screenshot({ path: path.join(f.output, 'Player-narrow.png') });
    assert.ok(await visible());
    await page.setViewportSize({ width: 1152, height: 648 });
    // Let Jellyfin itself advance the existing player and replace the item.
    await page.locator('video').evaluate(video => { video.currentTime = video.duration - 1; });
    await page.locator('.ryokan-counter[aria-label="Episode 6 of 12 · 6 left this season"]').waitFor({ state: 'attached' });
    await page.mouse.move(575, 300, { steps: 10 });
    assert.equal(await counter.innerText(), '6 left this season');
    assert.equal(await counter.locator('i.current').count(), 1);
    assert.deepEqual(requests, ['GET', 'GET']);
    // Let the response for E7 arrive only after another show has started.
    let release, arrived;
    const wait = new Promise(resolve => { release = resolve; });
    const held = new Promise(resolve => { arrived = resolve; });
    await page.route('**/RyokanCompanion/Counter/*', async route => {
        const response = await route.fetch();
        arrived(await response.json());
        await wait;
        await route.fulfill({ response });
    }, { times: 1 });
    await page.locator('video').evaluate(video => { video.currentTime = video.duration - 1; });
    const timeout = AbortSignal.timeout(15000);
    const result = await Promise.race([held, new Promise((_, reject) => {
        timeout.addEventListener('abort', () => reject(new Error('No E7 counter request')));
    })]);
    assert.equal(result.first, 7);
    await counter.waitFor({ state: 'detached' });
    await page.goBack();
    await counter.waitFor({ state: 'detached' });
    await play(f.partial);
    assert.equal(await counter.innerText(), '3 more available');
    const late = page.waitForResponse('**/RyokanCompanion/Counter/*');
    release();
    await (await late).finished();
    await page.waitForTimeout(150);
    assert.equal(await counter.innerText(), '3 more available');
    console.log('Verified counter visibility, auto-hide, autoplay, navigation and standalone playback.');
}

(async () => {
    const browser = await chromium.launch();
    try { await check(browser); }
    finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
