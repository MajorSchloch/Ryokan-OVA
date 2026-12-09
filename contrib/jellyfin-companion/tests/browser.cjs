const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const fixture = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'));
const { chromium } = require(fixture.playwright);

async function check(browser, width, height) {
    const page = await browser.newPage({ viewport: { width, height } });
    page.setDefaultTimeout(15000);
    await page.goto(fixture.base + '/web/');
    await page.locator('#txtManualName').fill(fixture.username);
    await page.locator('#txtManualPassword').fill(fixture.password);
    await page.getByRole('button', { name: 'Sign In', exact: true }).click();
    await page.waitForFunction(() => window.WatchGuardPoc?.isInstalled());
    if (width >= 1000) {
        await page.goto(fixture.base + '/web/#/home');
        await page.getByText('Anime', { exact: true }).filter({ visible: true }).first().click();
        const series = page.getByText('Monogatari', { exact: true }).and(page.locator('a')).filter({ visible: true }).first();
        await series.waitFor();
        if (fixture.output) {
            await page.screenshot({ path: path.join(fixture.output, 'anime-library.png') });
        }
        await series.click();
        await page.waitForURL('**/details?id=' + fixture.seriesId + '**');
    } else {
        await page.goto(fixture.base + '/web/#/details?id=' + fixture.seriesId);
    }
    const guide = page.getByRole('region', { name: 'Watch order' });
    await guide.waitFor();
    const order = guide.locator('.ryokan-guide-order');
    assert.equal(await order.getAttribute('open'), null);
    await order.locator(':scope > summary').click();
    assert.equal(await guide.locator('ol > li').count(), 14);
    assert.match(await guide.locator('ol > li').first().innerText(), /Watched/);
    assert.match(await guide.locator('ol > li').nth(1).innerText(), /Movie\s+Prequel to Bakemonogatari/);
    assert.match(await guide.locator('ol > li').nth(12).innerText(), /OVA/);

    const optional = guide.getByText('Optional branches', { exact: true });
    await optional.focus();
    await page.keyboard.press('Enter');
    await guide.getByText('Kizumonogatari: Koyomi Vamp', { exact: true }).waitFor();
    assert.match(await guide.locator('.ryokan-guide-branches').innerText(), /Not in this library/);
    const overflow = await guide.evaluate(panel => {
        const right = panel.getBoundingClientRect().right;
        const withGuide = document.documentElement.scrollWidth;
        panel.hidden = true;
        const withoutGuide = document.documentElement.scrollWidth;
        panel.hidden = false;
        return { right, withGuide, withoutGuide, viewport: innerWidth };
    });
    assert.ok(overflow.right <= width && overflow.withGuide <= Math.max(width, overflow.withoutGuide), JSON.stringify(overflow));
    const clearsPoster = await guide.evaluate(panel => {
        const box = panel.getBoundingClientRect();
        const detail = panel.closest('#itemDetailPage');
        return [...detail.querySelectorAll('.detailImageContainer')].every(poster => {
            const image = poster.getBoundingClientRect();
            return !image.width || !image.height
                || image.right <= box.left || box.right <= image.left
                || image.bottom <= box.top || box.bottom <= image.top;
        });
    });
    assert.equal(clearsPoster, true, 'The watch guide must clear the native cover column');

    if (fixture.output) {
        await page.screenshot({ path: path.join(fixture.output, 'monogatari-' + width + '.png'), fullPage: true });
    }

    if (width >= 1000) {
        const sent = page.waitForResponse(response => response.url().endsWith('/Play') && response.request().method() === 'POST');
        await guide.getByRole('button', { name: /Resume Kizumonogatari Part 1/ }).click();
        assert.equal((await sent).status(), 204);
        await page.waitForFunction(() => [...document.querySelectorAll('video')].some(video => video.currentTime >= 36));
        const playing = async id => {
            const api = window.ApiClient;
            const rows = await api.ajax({url: api.getUrl('Sessions', {deviceId: api.deviceId()}), type:'GET',dataType:'json'});
            return rows.some(session => session.NowPlayingItem?.Id === id);
        };
        await page.waitForFunction(playing, fixture.resumeEpisodeId, { polling: 500 });
        await page.locator('video').first().evaluate(video => { video.currentTime = video.duration - 1; });
        await page.waitForFunction(playing, fixture.nextFilmId, { polling: 500, timeout: 30000 });
    } else {
        await guide.getByRole('link', { name: 'Kizumonogatari Part 1: Tekketsu', exact: true }).click();
        await page.waitForURL('**/details?id=' + fixture.resumeReleaseId);
        await guide.waitFor({ state: 'detached' });
    }
    assert.equal(await page.evaluate(() => window.WatchGuardPoc.isInstalled()), true);
    await page.close();
}

(async () => {
    const browser = await chromium.launch({ headless: true });
    try {
        await check(browser, 1280, 960);
        await check(browser, 390, 844);
        console.log('Desktop and mobile Jellyfin Web passed. The guide resumed the saved episode and Jellyfin Web played the next film.');
    } finally {
        await browser.close();
    }
})().catch(error => { console.error(error); process.exitCode = 1; });
