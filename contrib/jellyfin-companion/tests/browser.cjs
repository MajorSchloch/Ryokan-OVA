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

    await guide.getByRole('link', { name: 'Kizumonogatari Part 1: Tekketsu', exact: true }).click();
    await page.waitForURL('**/details?id=' + fixture.resumeReleaseId);
    await guide.waitFor({ state: 'detached' });
    assert.equal(await page.evaluate(() => window.WatchGuardPoc.isInstalled()), true);
    await page.goto(fixture.base + '/web/#/details?id=' + fixture.resumeEpisodeId);
    const detail = page.locator('#itemDetailPage:not(.hide)').filter({
        has: page.locator('.btnPlaystate[data-id="' + fixture.resumeEpisodeId + '"]')
    });
    await detail.waitFor();
    const resume = detail.locator('.mainDetailButtons .btnResume:visible, .mainDetailButtons .btnPlay:visible').first();
    await resume.waitFor();
    if (width >= 1000) {
        const action = await resume.evaluate(button => button.getAttribute('title') || button.textContent.trim());
        await resume.click();
        try {
            await page.waitForFunction(() => [...document.querySelectorAll('video')].some(video => video.currentTime >= 36), undefined, { timeout: 15000 });
        } catch (error) {
            const times = await page.locator('video').evaluateAll(videos => videos.map(video => video.currentTime));
            console.error('Native playback diagnostic', { action, times });
            throw error;
        }
    }
    await page.close();
}

(async () => {
    const browser = await chromium.launch({ headless: true });
    try {
        await check(browser, 1280, 960);
        await check(browser, 390, 844);
        console.log('Desktop and mobile Jellyfin Web passed. WatchGuard loaded and native Resume opened at the saved position.');
    } finally {
        await browser.close();
    }
})().catch(error => { console.error(error); process.exitCode = 1; });
