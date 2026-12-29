const assert = require('node:assert/strict');
const path = require('node:path');
const fs = require('node:fs');
const f = JSON.parse(fs.readFileSync(0, 'utf8'));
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
    const nativeTitle = page.locator('.videoOsd-appBar > p');
    const compact = page.locator('.ryokan-compact-title');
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
    assert.equal(await counter.innerText(), '7 left · All available');
    assert.equal(await counter.getAttribute('aria-label'), 'Episode 5 of 12 · 7 left · All available');
    assert.match(await nativeTitle.innerText(), /S1:E5/);
    assert.equal(await compact.count(), 0);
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
    await page.locator('.ryokan-counter[aria-label="Episode 6 of 12 · 6 left · All available"]').waitFor({ state: 'attached' });
    await page.mouse.move(575, 300, { steps: 10 });
    assert.equal(await counter.innerText(), '6 left · All available');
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
    const airing = '7 left · 2 available · 5 upcoming';
    assert.equal(await counter.innerText(), airing);
    assert.equal(await compact.innerText(), 'Harbor - E05 - The Lighthouse');
    assert.ok(!await nativeTitle.isVisible());
    if (f.output) await page.screenshot({ path: path.join(f.output, 'Airing.png') });
    const late = page.waitForResponse('**/RyokanCompanion/Counter/*');
    release();
    await (await late).finished();
    await page.waitForTimeout(150);
    assert.equal(await counter.innerText(), airing);
    for (const width of [390, 320]) {
        await page.setViewportSize({ width, height: 740 });
        await page.mouse.move(180, 325, { steps: 6 });
        await page.waitForTimeout(420);
        assert.ok(await visible());
        assert.ok(await compact.isVisible());
        if (f.output) await page.screenshot({ path: path.join(f.output, 'Airing-' + width + '.png') });
    }

    // Simulate the next Ryokan snapshot with a newly tracked sequel. Advance
    // only the browser clock. Jellyfin's item and video must stay in place.
    const original = await nativeTitle.textContent();
    const video = await page.locator('video').elementHandle();
    const snapshot = JSON.parse(fs.readFileSync(f.status, 'utf8'));
    delete snapshot.seasons[0].singleMainSeason;
    snapshot.seasons[0].upcoming = [9, 10, 11, 12];
    fs.writeFileSync(f.status + '.tmp', JSON.stringify(snapshot));
    fs.renameSync(f.status + '.tmp', f.status);
    // Wait for the bind mount from the server's perspective before moving
    // the client clock. A host rename can reach Docker Desktop asynchronously.
    for (let attempt = 0; ; attempt++) {
        const result = await page.evaluate(id => {
            const api = window.ApiClient;
            return api.ajax({ url: api.getUrl('RyokanCompanion/Counter/' + id), type: 'GET',
                dataType: 'json', cache: false });
        }, f.partial);
        if (result?.upcoming === 4 && !result.compactSeriesName) break;
        assert.ok(attempt < 30, 'Jellyfin did not see the updated season snapshot');
        await page.waitForTimeout(150);
    }
    async function advance() {
        const response = page.waitForResponse('**/RyokanCompanion/Counter/*');
        await page.evaluate(() => {
            const now = Date.now;
            Date.now = () => now() + 70000;
            window.dispatchEvent(new Event('pageshow'));
        });
        await (await response).finished();
    }
    await advance();
    await page.mouse.move(210, 330, { steps: 6 });
    await compact.waitFor({ state: 'detached' });
    assert.ok(await nativeTitle.isVisible());
    assert.equal(await nativeTitle.textContent(), original);
    assert.match(original, /S1:E5/);
    assert.equal(await counter.innerText(), '7 left · 2 available · 4 upcoming');
    assert.ok(await video.evaluate(v => v === document.querySelector('video') && !v.paused));
    if (f.output) await page.screenshot({ path: path.join(f.output, 'Sequel-added.png') });

    // A snapshot can expire during playback. Fall back to the native title
    // and recover the counter without restarting the video.
    await page.route('**/RyokanCompanion/Counter/*', route => route.fulfill({ status: 204 }), { times: 1 });
    await advance();
    await counter.waitFor({ state: 'detached' });
    assert.equal(await nativeTitle.textContent(), original);
    await advance();
    await counter.waitFor({ state: 'attached' });
    assert.equal(await counter.textContent(), '7 left · 2 available · 4 upcoming');
    console.log('Verified controls, autoplay, late responses, narrow screens and automatic S1 restoration during playback.');
}

(async () => {
    const browser = await chromium.launch();
    try { await check(browser); }
    finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
