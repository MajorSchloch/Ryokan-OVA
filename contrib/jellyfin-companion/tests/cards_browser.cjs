const assert = require('node:assert/strict');
const path = require('node:path');
const fixture = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
const { chromium } = require(fixture.playwright);

async function check(browser, mode, width, height) {
    const page = await browser.newPage({ viewport: { width, height } });
    page.setDefaultTimeout(15000);
    if (mode === 'tv') await page.addInitScript(() => localStorage.setItem('layout', 'tv'));
    const row = fixture.resume ? 'Resume' : 'NextUp';
    const response = page.waitForResponse(res => {
        const url = new URL(res.url());
        return url.pathname.endsWith('/' + row) && (!fixture.resume || url.searchParams.get('mediaTypes') === 'Video');
    });
    await page.goto(fixture.base + '/web/');
    await page.locator('#txtManualName').fill('Viewer');
    await page.locator('#txtManualPassword').fill(fixture.password);
    await page.getByRole('button', { name: 'Sign In', exact: true }).click();
    await page.waitForURL('**/home');
    const items = (await (await response).json()).Items;
    const film = items.find(item => item.Id === fixture.film);
    assert.ok(film, row + ' should include the film');
    assert.equal(film.SeriesId, fixture.series);
    assert.ok(film.ParentIndexNumber == null && film.IndexNumber == null, 'Web slot ' +
        film.ParentIndexNumber + ':' + film.IndexNumber + ' ' + film.Name);
    if (fixture.resume) assert.equal(film.UserData.PlaybackPositionTicks, 370000000);
    const section = page.locator('#homeTab .verticalSection').filter({
        has: page.getByRole('heading', { name: fixture.resume ? 'Continue Watching' : 'Next Up', exact: true })
    });
    const card = section.locator('.card[data-id="' + fixture.film + '"]');
    await card.waitFor();
    assert.equal(await card.locator('.cardText-first').innerText(), 'KonoSuba');
    assert.equal(await card.locator('.cardText-secondary').innerText(), 'Legend of Crimson · Movie');
    if (fixture.output) await card.screenshot({path: path.join(fixture.output, row + '-' + mode + '.png')});
    const recent = page.locator('#homeTab .verticalSection').filter({
        hasText: 'Recently Added in Anime'
    }).locator('.card[data-id="' + fixture.season + '"]');
    await recent.waitFor();
    assert.equal(await recent.locator('.cardText-first').innerText(), 'KonoSuba');
    assert.equal(await recent.locator('.cardText-secondary').innerText(), 'Legend of Crimson · Movie');
    if (fixture.output) await recent.screenshot({path: path.join(fixture.output, 'Latest-' + mode + '.png')});
    if (mode === 'tv') {
        await recent.press('Enter');
        await page.waitForURL('**/details?id=' + fixture.season + '**');
    } else if (mode === 'phone') {
        await recent.locator('.cardText-secondary a').click();
        await page.waitForURL('**/details?id=' + fixture.season + '**');
    } else if (fixture.resume) {
        await card.hover();
        await card.locator('[data-action="resume"]').click();
        await page.waitForFunction(() => [...document.querySelectorAll('video')]
            .some(video => !video.paused && video.currentTime >= 36 && video.currentTime < 45));
    } else {
        await card.locator('.cardText-secondary a').click();
        await page.waitForURL('**/details?id=' + fixture.film + '**');
    }
    await page.close();
}

(async () => {
    const browser = await chromium.launch();
    try {
        await check(browser, 'phone', 390, 844);
        await check(browser, 'tv', 1280, 960);
        await check(browser, 'desktop', 1440, 960);
        console.log('Checked ' + (fixture.resume ? 'Continue Watching' : 'Next Up') + ' and Recently Added on desktop, narrow and TV layouts.');
    } finally {
        await browser.close();
    }
})().catch(error => { console.error(error); process.exitCode = 1; });
