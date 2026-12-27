// RYOKAN_NAVIGATION_PREVIEW=1 RYOKAN_NAVIGATION_PREVIEW_PORT=0 RYOKAN_PLAYWRIGHT_MODULE=/path/to/playwright/index.mjs \
//   cargo test --lib --features test-support navigation_browser_preview -- --ignored --nocapture
import assert from 'node:assert/strict';
import { pathToFileURL } from 'node:url';
const { chromium } = await import(pathToFileURL(process.env.RYOKAN_PLAYWRIGHT_MODULE).href);
const origin = process.argv[2];
assert.match(origin, /^http:\/\/127\.0\.0\.1:\d+$/);
const browser = await chromium.launch({ executablePath: process.env.RYOKAN_CHROME_BIN, headless: true });
const page = await browser.newPage();
const errors = [];
page.on('pageerror', error => errors.push(error.message));
await page.route('**/*', route => new URL(route.request().url()).origin === origin ? route.continue() : route.abort());
page.setDefaultTimeout(6000);
const url = () => new URL(page.url());
const card = title => page.locator('.franchise-card').filter({ hasText: title }).first();
const count = () => page.locator('[data-franchise-release]:not([hidden])').count();
try {
    for (const width of [1366, 390]) {
        await page.setViewportSize({ width, height: 760 });
        await page.goto(origin + '/?sort=title_desc');
        await page.locator('#library-search').fill('Black Clover');
        await page.locator('#library-status label:has([value="missing"])').click();
        const library = page.url();
        assert.equal(url().searchParams.get('search'), 'Black Clover');
        assert.equal(url().searchParams.get('sort'), 'title_desc');
        assert.equal(url().searchParams.get('status'), 'missing');
        const pill = card('Black Clover').locator('.franchise-status-missing');
        await pill.scrollIntoViewIfNeeded();
        const top = await page.evaluate(() => scrollY);
        await pill.click();
        await page.locator('[data-remove-filter="f_status"]').waitFor();
        assert.equal(await count(), 1);
        await page.locator('#franchise-release-1501 .franchise-release-cover').click();
        await page.locator('.btn[data-franchise-back]').click();
        await page.locator('[data-remove-filter="f_status"]').waitFor();
        assert.equal(url().searchParams.get('f_status'), 'missing');
        await page.locator('#release-filter-query').fill('Season 2');
        await page.locator('[data-remove-filter="f_status"]').click();
        assert.equal(url().searchParams.has('f_status'), false);
        assert.equal(url().searchParams.get('f_q'), 'Season 2');
        await page.locator('[data-library-back]').click();
        await page.waitForURL(library);
        await page.waitForFunction(y => Math.abs(scrollY - y) < 3, top);
        await card('Black Clover').locator('.franchise-card-open').click();
        await page.locator('[data-franchise-count]').waitFor();
        assert.equal(await count(), 2);

        await page.goto(origin + '/?search=Monogatari');
        await card('Monogatari').locator('.franchise-card-open').click();
        await page.locator('[data-filter-options] summary').click();
        const order = page.locator('input[name=f_order]:checked');
        await order.focus();
        await page.keyboard.press('ArrowLeft');
        await page.waitForURL(/f_order=storylines/);
        await page.waitForFunction(() => document.activeElement.matches('input[name=f_order][value=storylines]'));
        await page.locator('[data-filter-options] summary').click();
        await page.locator('#release-filter-query').fill('Nisemonogatari');
        const release = page.locator('details[open] #franchise-release-200 .franchise-release-cover');
        await release.waitFor();
        const filtered = page.url();
        await release.click();
        await page.locator('[data-franchise-back]').first().waitFor();
        await page.goBack();
        await page.waitForURL(filtered);
        await release.waitFor();
        await page.locator('#release-filter-query').fill('No such title');
        await page.locator('[data-franchise-empty]').waitFor();
        await page.locator('[data-franchise-reset]').click();
        assert.equal(url().searchParams.get('f_order'), 'storylines');
        assert.equal(url().searchParams.has('f_q'), false);
        assert.ok(await count() > 1);
        await page.reload();
        await page.locator('[data-franchise-count]').waitFor();
        assert.equal(url().searchParams.get('return_to'), '/?search=Monogatari');
        assert.equal(url().searchParams.get('f_order'), 'storylines');
        assert.equal(await page.locator('[data-remove-filter]').count(), 0);
        assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));

        for (const source of ['/wanted?tab=missing', '/calendar?date=2026-01-01&range=day&search=Black&status=missing']) {
            await page.goto(origin + source);
            await page.locator('a[href="/anime/anilist/1501?episode=12"]').click();
            await page.locator('#episode-12[data-current-episode] .episode-return').click();
            await page.waitForURL(origin + source);
        }
    }
    assert.deepEqual(errors, []);
} finally {
    await browser.close();
}
