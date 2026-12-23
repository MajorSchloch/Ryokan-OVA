// Run against a local fixture containing 16+ untracked TV premieres titled
// "Calendar ..." with an 82% score in the 28 days through yesterday.
import assert from 'node:assert/strict';
import { pathToFileURL } from 'node:url';
import fs from 'node:fs';
const { chromium } = await import(pathToFileURL(process.env.RYOKAN_PLAYWRIGHT_MODULE).href);
const executablePath = process.env.RYOKAN_CHROME_BIN || '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const browser = await chromium.launch({ executablePath, headless: true });
const page = await browser.newPage({ storageState: process.env.RYOKAN_CALENDAR_STORAGE_STATE, viewport: { width: 1440, height: 900 } });
const errors = [];
page.on('pageerror', error => errors.push(error.message));
const origin = process.argv[2];
await page.route('**/*', route => {
    const url = new URL(route.request().url());
    if (url.origin !== origin) return route.abort();
    // Returning from a short page exercises the boosted history restore
    // without fetching detail metadata for synthetic fixture IDs.
    if (url.pathname.startsWith('/anime/anilist/')) {
        return route.fulfill({ contentType: 'text/html', body: '<html><body><h2>Title details</h2></body></html>' });
    }
    return route.continue();
});
const screenshots = process.env.RYOKAN_CALENDAR_SCREENSHOTS;
if (screenshots) fs.mkdirSync(screenshots, { recursive: true });
const link = name => page.getByRole('link', { name, exact: true });
const assertWidth = async () => assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
try {
    await page.goto(origin + '/calendar/upcoming');
    await page.waitForFunction(() => !!window.htmx);
    const today = await page.locator('#premiere-date').inputValue();
    const relative = days => new Date(Date.parse(today) + days * 86_400_000).toISOString().slice(0, 10);
    await link('Previous').focus();
    await page.keyboard.press('Enter');
    await page.locator('.calendar-period[data-date="' + relative(-28) + '"][data-end="' + relative(-1) + '"]').waitFor();
    await page.locator('#upcoming-search').fill('Calendar');
    await page.locator('#upcoming-rating').fill('82');
    await page.getByRole('radio', { name: 'Outside library' }).check();
    await page.getByRole('checkbox', { name: 'TV', exact: true }).check();
    await page.getByRole('checkbox', { name: 'OVA', exact: true }).check();
    await page.getByRole('button', { name: 'Apply filters' }).click();
    await link('Reset filters').waitFor();
    const filtered = page.url();
    const params = new URL(filtered).searchParams;
    assert.equal(params.get('date'), relative(-28));
    assert.deepEqual(params.getAll('format'), ['TV', 'OVA']);
    assert.equal(params.get('library'), 'outside');
    assert.equal(params.get('min_rating'), '82');
    assert.equal(params.get('search'), 'Calendar');
    const cards = page.locator('.discovery-card');
    assert.ok(await cards.count() >= 16);
    assert.ok(await cards.locator('.provider-rating').filter({ hasText: '82%' }).count() >= 16);
    await assertWidth();
    if (screenshots) await page.screenshot({ path: screenshots + '/premieres-desktop.png' });

    await page.setViewportSize({ width: 360, height: 800 });
    await assertWidth();
    const toggle = page.locator('.discovery-filter-toggle');
    await toggle.waitFor();
    assert.match(await toggle.innerText(), /5 active/);
    assert.equal(await toggle.getAttribute('aria-expanded'), 'false');
    const first = await cards.first().boundingBox();
    assert.ok(first.y >= 56 && first.y + first.height < 740, 'First premiere is visible above the navigation bar');
    if (screenshots) await page.screenshot({ path: screenshots + '/premieres-mobile.png' });
    await toggle.focus();
    await page.keyboard.press('Enter');
    await page.locator('#upcoming-search').waitFor();
    await assertWidth();
    if (screenshots) await page.screenshot({ path: screenshots + '/premieres-filters-mobile.png' });
    await toggle.click();
    assert.equal(await page.locator('#upcoming-search').isVisible(), false);
    const title = cards.nth(12).locator('.discovery-info > a');
    await title.evaluate(el => el.scrollIntoView({ block: 'center' }));
    const saved = await page.evaluate(() => scrollY);
    assert.ok(saved > 600);
    await title.click();
    await page.getByRole('heading', { name: 'Title details' }).waitFor();
    await page.goBack();
    await title.waitFor();
    await page.waitForFunction(y => Math.abs(scrollY - y) < 3, saved);
    assert.equal(page.url(), filtered);
    await toggle.click();
    assert.equal(await page.locator('#upcoming-search').inputValue(), 'Calendar');
    assert.equal(await page.locator('#upcoming-rating').inputValue(), '82');
    assert.ok(await page.getByRole('radio', { name: 'Outside library' }).isChecked());
    assert.equal(await page.locator('.discovery-filters [name=format]:checked').count(), 2);

    await link('All upcoming').click();
    await page.locator('.calendar-period:not([data-end])').waitFor();
    assert.deepEqual(new URL(page.url()).searchParams.getAll('format'), ['TV', 'OVA']);
    await link('Previous').click();
    await page.locator('.calendar-period[data-end="' + relative(-1) + '"]').waitFor();
    assert.equal(new URL(page.url()).searchParams.get('min_rating'), '82');
    await toggle.click();
    await link('Reset filters').click();
    await page.waitForURL(url => url.search === '?date=' + relative(-28));
    await assertWidth();
    assert.deepEqual(errors, []);
    console.log('PASS Upcoming anime navigation, filter combinations, scores, mobile layout and Back position');
} finally { await browser.close(); }
