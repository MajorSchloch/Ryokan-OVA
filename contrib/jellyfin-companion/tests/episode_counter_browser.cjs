const assert = require('node:assert/strict');
const path = require('node:path');
const fs = require('node:fs');
const f = JSON.parse(fs.readFileSync(0, 'utf8'));
const { chromium } = require(f.playwright);

async function check(browser) {
    const page = await browser.newPage({ viewport: { width: 1152, height: 648 }, hasTouch: true,
        isMobile: !!process.env.COUNTER_MOBILE,
        locale: 'en-US', timezoneId: 'America/Los_Angeles' });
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
    const row = page.locator('#itemDetailPage:not(.hide) .ryokan-availability');
    async function details(id, text, file) {
        await page.goto(f.base + '/web/#/details?id=' + id);
        const view = page.locator('#itemDetailPage:not(.hide):has(.btnPlaystate[data-id="' + id + '"])');
        await view.waitFor();
        await view.locator('.ryokan-availability').filter({ hasText: text }).waitFor();
        assert.equal(await row.count(), 1);
        assert.ok(await row.evaluate(el => el.scrollWidth <= el.clientWidth && el.getBoundingClientRect().right <= innerWidth));
        if (f.output) await row.screenshot({ path: path.join(f.output, file + '.png') });
    }
    await details(f.series, '14 of 16 episodes available', 'Grouped');
    assert.equal(await page.locator('.ryokan-franchise-guide').count(), 1);
    await details(f.season, '2 of 4 episodes available', 'Season');
    assert.equal(await page.locator('.ryokan-franchise-guide').count(), 0);
    await page.setViewportSize({ width: 320, height: 640 });
    await details(f.harbor, '7 of 12 episodes available · 5 upcoming', 'Standalone');
    assert.match(await row.innerText(), /Next airing · Episode 8/);
    await details(f.standalone, 'Next airing · Episode 8', 'Standalone-season');
    await page.goto(f.base + '/web/#/details?id=' + f.film);
    await page.locator('#itemDetailPage:not(.hide) .btnPlaystate[data-id="' + f.film + '"]').waitFor({ state: 'attached' });
    assert.equal(await row.count(), 0);
    await page.setViewportSize({ width: 1152, height: 648 });
    const counter = page.locator('.ryokan-counter');
    const nativeTitle = page.locator('.videoOsd-appBar > p');
    const compact = page.locator('.ryokan-compact-title');
    const mobile = page.locator('.ryokan-mobile-title');
    const panel = page.getByRole('region', { name: 'Episode details' });
    async function checkPanel() {
        await panel.waitFor({ state: 'visible' });
        assert.equal(await counter.getAttribute('aria-expanded'), 'true');
        assert.ok(await panel.evaluate(el => {
            const r = el.getBoundingClientRect();
            return r.left >= 0 && r.right <= innerWidth && r.top >= 0 && r.bottom <= innerHeight &&
                el.scrollWidth === el.clientWidth && !document.querySelector('video').paused;
        }));
    }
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
    await counter.focus();
    await page.keyboard.press('Enter');
    await checkPanel();
    assert.match(await panel.innerText(), /Episode 6 · Available/);
    assert.match(await panel.innerText(), /After this season[\s\S]*Interlude · Optional OVA[\s\S]*Play All → Voyage · ONA/);
    if (f.output) await page.screenshot({ path: path.join(f.output, 'Order.png') });
    await page.keyboard.press('Escape');
    assert.equal(await panel.count(), 0);
    assert.equal(await counter.getAttribute('aria-expanded'), 'false');
    assert.ok(await counter.evaluate(el => document.activeElement === el));
    await page.setViewportSize({ width: 390, height: 740 });
    await page.mouse.move(225, 325, { steps: 6 });
    await page.waitForTimeout(420);
    if (f.output) await page.screenshot({ path: path.join(f.output, 'Player-narrow.png') });
    assert.ok(await visible());
    assert.equal(await mobile.locator('b').innerText(), 'S1:E5');
    await counter.tap();
    await checkPanel();
    await panel.getByRole('button').tap();
    assert.equal(await panel.count(), 0);
    // A long title can only truncate the name. Never show a year or
    // Jellyfin's generated season/episode filename as the label.
    const originalTitle = await nativeTitle.textContent();
    const longName = 'A Very Long Title That Would Otherwise Push The Episode Off Screen';
    for (const suffix of [' (2026)', ' - ' + longName + ' S02E05']) {
        await nativeTitle.evaluate((el, text) => { el.firstChild.nodeValue = text; },
            longName + ' - S2:E5' + suffix);
        await page.waitForFunction(() => document.querySelector('.ryokan-mobile-title b')?.textContent === 'S2:E5');
        assert.equal(await mobile.locator('span').innerText(), longName);
        assert.ok(await mobile.locator('b').evaluate(el => el.scrollWidth <= el.clientWidth));
    }
    await nativeTitle.evaluate((el, text) => { el.firstChild.nodeValue = text; }, originalTitle);
    await page.setViewportSize({ width: 640, height: 320 });
    await counter.tap();
    await checkPanel();
    assert.ok(await panel.evaluate(el => el.getBoundingClientRect().bottom < innerHeight - 80));
    if (f.output) await page.screenshot({ path: path.join(f.output, 'Landscape.png') });
    await page.touchscreen.tap(22, 185);
    assert.equal(await panel.count(), 0);
    await page.setViewportSize({ width: 1152, height: 648 });
    await counter.click();
    await checkPanel();
    assert.deepEqual(requests, ['GET']);
    // Let Jellyfin itself advance the existing player and replace the item.
    await page.locator('video').evaluate(video => { video.currentTime = video.duration - 1; });
    await page.locator('.ryokan-counter[aria-label="Episode 6 of 12 · 6 left · All available"]').waitFor({ state: 'attached' });
    await page.mouse.move(575, 300, { steps: 10 });
    assert.equal(await counter.innerText(), '6 left · All available');
    assert.equal(await panel.count(), 0);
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
        assert.ok(!await compact.isVisible());
        assert.equal(await mobile.locator('b').innerText(), 'E05');
        assert.ok(await mobile.locator('b').evaluate(el => el.scrollWidth <= el.clientWidth));
        if (f.output) await page.screenshot({ path: path.join(f.output, 'Airing-' + width + '.png') });
        await counter.tap();
        await checkPanel();
        const time = JSON.parse(fs.readFileSync(f.status, 'utf8')).seasons[0].nextAiring.at;
        const local = await page.evaluate(at => new Date(at * 1000).toLocaleString(undefined,
            { dateStyle: 'medium', timeStyle: 'short' }), time);
        assert.ok((await panel.innerText()).includes('Episode 8 · ' + local));
        if (f.output) await page.screenshot({ path: path.join(f.output, 'Details-' + width + '.png') });
        if (width === 390) await counter.tap();
    }

    // Simulate the next Ryokan snapshot with a newly tracked sequel. Advance
    // only the browser clock. Jellyfin's item and video must stay in place.
    const original = await nativeTitle.textContent();
    const video = await page.locator('video').elementHandle();
    const snapshot = JSON.parse(fs.readFileSync(f.status, 'utf8'));
    delete snapshot.seasons[0].singleMainSeason;
    snapshot.seasons[0].upcoming = [9, 10, 11, 12];
    snapshot.seasons[0].nextAiring = { episode: 9, date: '2099-07-12' };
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
    await checkPanel();
    assert.match(await panel.innerText(), /Episode 9 · Jul 12, 2099$/);
    assert.equal(await mobile.locator('b').innerText(), 'S1:E5');
    assert.equal(await nativeTitle.textContent(), original);
    assert.match(original, /S1:E5/);
    assert.equal(await counter.innerText(), '7 left');
    assert.equal(await counter.textContent(), '7 left · 2 available · 4 upcoming');
    assert.ok(await video.evaluate(v => v === document.querySelector('video') && !v.paused));
    if (f.output) await page.screenshot({ path: path.join(f.output, 'Sequel-added.png') });

    // A snapshot can expire during playback. Fall back to the native title
    // and recover the counter without restarting the video.
    await page.route('**/RyokanCompanion/Counter/*', route => route.fulfill({ status: 204 }), { times: 1 });
    await advance();
    await counter.waitFor({ state: 'detached' });
    assert.equal(await panel.count(), 0);
    assert.equal(await mobile.count(), 0);
    assert.ok(await nativeTitle.isVisible());
    assert.equal(await nativeTitle.textContent(), original);
    await advance();
    await counter.waitFor({ state: 'attached' });
    assert.equal(await counter.textContent(), '7 left · 2 available · 4 upcoming');
    await page.goBack();
    await counter.waitFor({ state: 'detached' });
    await play(f.bridge);
    await page.getByRole('button', { name: 'Watch order', exact: true }).tap();
    await checkPanel();
    assert.equal(await counter.innerText(), 'Watch order');
    assert.doesNotMatch(await panel.innerText(), /Season finale|Episode 1 of 1/);
    assert.match(await panel.innerText(), /Missing · Low Tide · Special[\s\S]*Play All → On the Horizon/);
    if (f.output) await page.screenshot({path: path.join(f.output, 'Movie.png')});
    console.log('Verified controls, autoplay, late responses, narrow screens and automatic S1 restoration during playback.');
}

(async () => {
    const browser = await chromium.launch();
    try { await check(browser); }
    finally { await browser.close(); }
})().catch(error => { console.error(error); process.exitCode = 1; });
