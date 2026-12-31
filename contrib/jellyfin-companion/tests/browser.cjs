const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const fixture = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'));
const { chromium } = require(fixture.playwright);

async function checkTvRemote(browser, storageState) {
    const page = await browser.newPage({ viewport: { width: 1280, height: 960 }, storageState });
    try {
        await page.addInitScript(() => localStorage.setItem('layout', 'tv'));
        await page.goto(fixture.base + '/web/#/details?id=' + fixture.seriesId);
        const guide = page.locator('html.layout-tv').getByRole('region', { name: 'Watch order' });
        const summary = guide.locator('summary');
        const seasonCard = page.locator('#itemDetailPage:not(.hide) .card[data-id="' + fixture.resumeReleaseId + '"]');
        await seasonCard.first().waitFor();
        await summary.focus();
        await page.keyboard.press('Enter');
        await guide.getByRole('link', { name: 'Bakemonogatari', exact: true }).waitFor();
        const nextTab = guide.getByRole('tab', { name: 'Up next' });
        await nextTab.focus();
        await page.keyboard.press('Enter');
        await guide.getByRole('button', { name: /Resume Kizumonogatari/ }).waitFor();
        await page.keyboard.press('Escape');
        assert.ok(await summary.evaluate(el => document.activeElement === el && !el.parentElement.open));

        // Jellyfin's remote navigation uses geometry, including controls omitted from the accessibility tree.
        const hiddenTargets = await guide.locator('a, button, [role="tabpanel"]').evaluateAll(elements =>
            elements.filter(el => {
                const rect = el.getBoundingClientRect();
                return rect.width && rect.height;
            }).map(el => el.id || el.className));
        await page.keyboard.press('ArrowDown');
        const focusedControl = () => {
            const el = document.activeElement;
            const rect = el.getBoundingClientRect();
            return {
                visible: !!(rect.width && rect.height),
                detail: !!el.closest('#itemDetailPage:not(.hide)'),
                guide: !!el.closest('.ryokan-franchise-guide'),
                control: el.className
            };
        };
        try {
            await page.locator('#itemDetailPage:not(.hide) :focus:visible:not(.ryokan-franchise-guide *)')
                .waitFor({ timeout: 5000 });
        } catch (error) {
            if (error.name !== 'TimeoutError') throw error;
            assert.fail('Down did not leave the closed guide: ' + JSON.stringify({
                focus: await page.evaluate(focusedControl), hiddenTargets
            }));
        }
        assert.deepEqual(hiddenTargets, [], 'Closed guide controls must have no focus geometry');
        const onward = await page.evaluate(focusedControl);
        await summary.focus();
        await page.keyboard.press('Enter');
        assert.equal(await nextTab.getAttribute('aria-selected'), 'true');
        console.log('Jellyfin TV ArrowDown reached ' + onward.control + ' after closing the watch guide in Chromium ' + browser.version());
    } finally {
        await page.close();
    }
}

async function check(browser, width, height) {
    const page = await browser.newPage({ viewport: { width, height } });
    page.setDefaultTimeout(15000);
    let playbackRequests = 0;
    page.on('request', request => {
        if (request.method() === 'POST' && request.url().endsWith('/Play')) playbackRequests++;
    });
    await page.goto(fixture.base + '/web/');
    await page.locator('#txtManualName').fill(fixture.username);
    await page.locator('#txtManualPassword').fill(fixture.password);
    await page.getByRole('button', { name: 'Sign In', exact: true }).click();
    await page.waitForFunction(() => window.WatchGuardPoc?.isInstalled());
    if (width >= 1000) {
        await page.waitForURL('**/home');
        await checkTvRemote(browser, await page.context().storageState());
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
    const summary = guide.locator('summary.focusable');
    const order = guide.getByRole('tabpanel', { name: 'Order', exact: true });
    const orderTab = guide.getByRole('tab', { name: 'Order', exact: true });
    const nextTab = guide.getByRole('tab', { name: 'Up next', exact: true });
    const branchesTab = guide.getByRole('tab', { name: 'Branches', exact: true });
    assert.equal(await guide.getByRole('tablist').count(), 0, 'The initial row is collapsed');
    if (fixture.output) {
        await guide.screenshot({ path: path.join(fixture.output, 'watch-order-collapsed-' + width + '.png') });
    }
    await summary.focus();
    await page.keyboard.press('Enter');
    await order.waitFor();
    assert.equal(await orderTab.getAttribute('aria-selected'), 'true');
    assert.equal(await guide.getByRole('tab').count(), 3);
    assert.match(await order.innerText(), /Start with Bakemonogatari/);
    assert.equal(await order.locator('ol > li').count(), 14);
    // The pilot has only E1 of 15. Watching that one file does not
    // complete the season, even though its Jellyfin played flag is true.
    const first = await order.locator('ol > li').first().innerText();
    assert.match(first, /Episodes 2–15 · This episode is unavailable/);
    assert.doesNotMatch(first, /Watched/);
    assert.match(await order.locator('ol > li').nth(1).innerText(), /Movie\s+Prequel to Bakemonogatari/);
    assert.match(await order.locator('ol > li').nth(12).innerText(), /OVA/);

    if (fixture.output) {
        await page.screenshot({ path: path.join(fixture.output, 'watch-order-expanded-' + width + '.png') });
    }
    await page.keyboard.press('Tab');
    assert.equal(await orderTab.evaluate(el => el === document.activeElement), true);
    await page.keyboard.press('ArrowRight');
    assert.equal(await nextTab.getAttribute('aria-selected'), 'true');
    assert.equal(await nextTab.evaluate(el => el === document.activeElement), true);
    await page.keyboard.press('End');
    await guide.getByRole('tabpanel', { name: 'Branches', exact: true }).waitFor();
    assert.equal(await branchesTab.getAttribute('aria-selected'), 'true');
    await guide.getByRole('heading', { name: 'Related releases', exact: true }).waitFor();
    await guide.getByText('Kizumonogatari: Koyomi Vamp', { exact: true }).waitFor();
    assert.match(await guide.getByRole('tabpanel').innerText(), /Unavailable/);
    assert.equal(await guide.getByRole('heading', { name: 'Other storylines', exact: true }).count(), 0);

    await page.keyboard.press('Escape');
    assert.equal(await guide.getByRole('tablist').count(), 0);
    assert.equal(await summary.evaluate(el => el === document.activeElement), true);
    await page.keyboard.press('Enter');
    assert.equal(await branchesTab.getAttribute('aria-selected'), 'true');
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

    assert.equal(playbackRequests, 0, 'Opening or browsing the watch guide must not start playback');
    if (width >= 1000) {
        await nextTab.click();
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
        const filmCounter = page.waitForResponse(response =>
            new URL(response.url()).pathname.endsWith('/RyokanCompanion/Counter/' + fixture.nextFilmId));
        await page.locator('video').first().evaluate(video => { video.currentTime = video.duration - 1; });
        const [response] = await Promise.all([filmCounter,
            page.waitForFunction(playing, fixture.nextFilmId, { polling: 500, timeout: 30000 })]);
        const { total, afterSeason } = await response.json();
        assert.equal(total, 1);
        assert.ok(afterSeason.title);
        // The session and OSD update independently. Check the new film's
        // transition, never a momentary absence between the two controls.
        const button = page.locator('.ryokan-counter[aria-label="Watch order"]');
        await button.waitFor({ state: 'attached' });
        assert.equal(await button.textContent(), 'Watch order');
        assert.equal(await button.locator('.ryokan-counter-ticks, .ryokan-counter-counts').count(), 0);
        await button.evaluate(node => node.click());
        const panel = page.locator('.ryokan-counter-info');
        await panel.getByText(afterSeason.title, { exact: false }).first().waitFor();
        assert.doesNotMatch(await panel.innerText(), /Season finale|Episode 1 of 1/);
    } else {
        await orderTab.click();
        await order.getByRole('link', { name: 'Kizumonogatari Part 1: Tekketsu', exact: true }).click();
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
