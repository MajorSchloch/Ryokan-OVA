const assert = require('node:assert/strict');
const path = require('node:path');
const fixture = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
const { chromium } = require(fixture.playwright);

async function check(browser, mode, width, height) {
    const page = await browser.newPage({ viewport: { width, height } });
    page.setDefaultTimeout(15000);
    if (mode === 'tv') await page.addInitScript(() => localStorage.setItem('layout', 'tv'));
    let plays = 0;
    page.on('request', request => {
        if (request.method() === 'POST' && request.url().endsWith('/Play')) plays++;
    });
    await page.goto(fixture.base + '/web/');
    await page.locator('#txtManualName').fill('Viewer');
    await page.locator('#txtManualPassword').fill(fixture.password);
    await page.getByRole('button', { name: 'Sign In', exact: true }).click();
    await page.waitForURL('**/home');
    await page.goto(fixture.base + '/web/#/details?id=' + fixture.series);
    const guide = page.getByRole('region', { name: 'Watch order' });
    const summary = guide.locator('summary');
    await summary.focus();
    await page.keyboard.press('Enter');
    await guide.getByRole('tab', { name: 'Up next' }).click();
    const main = guide.getByRole('link', { name: /Bridge film/ });
    const bonus = guide.getByRole('link', { name: /Alternate ending/ });
    await bonus.waitFor();
    assert.match(await main.innerText(), /Movie · 10 min/);
    assert.doesNotMatch(await main.innerText(), /Episode 1/);
    assert.match(await bonus.innerText(), /Special · 10 min/);
    assert.equal(await main.getAttribute('href'), '#/details?id=' + fixture.film);
    assert.equal(await bonus.getAttribute('href'), '#/details?id=' + fixture.bonus);
    assert.ok(await guide.evaluate(el => el.scrollWidth <= el.clientWidth && el.getBoundingClientRect().right <= innerWidth));
    if (fixture.output) await guide.screenshot({path: path.join(fixture.output, mode + '.png')});
    await bonus.focus();
    await page.keyboard.press('Escape');
    assert.ok(await summary.evaluate(el => document.activeElement === el && !el.parentElement.open));
    await page.keyboard.press('Enter');
    await bonus.click();
    await page.waitForURL('**/details?id=' + fixture.bonus + '**');
    assert.equal(plays, 0);
    await page.close();
}

(async () => {
    const browser = await chromium.launch();
    try {
        await check(browser, 'desktop', 1280, 960);
        await check(browser, 'phone', 390, 844);
        await check(browser, 'tv', 1280, 960);
        console.log('Optional choices, keyboard focus and navigation passed on desktop, narrow and TV layouts.');
    } finally {
        await browser.close();
    }
})().catch(error => { console.error(error); process.exitCode = 1; });
