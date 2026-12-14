const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const fixture = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'));
const { chromium } = require(fixture.playwright);

(async () => {
    const browser = await chromium.launch({ headless: true });
    try {
        for (const width of [1280, 390]) {
            const page = await browser.newPage({ viewport: { width, height: 900 } });
            await page.goto(fixture.base + '/web/');
            await page.locator('#txtManualName').fill(fixture.username);
            await page.locator('#txtManualPassword').fill(fixture.password);
            await page.getByRole('button', { name: 'Sign In', exact: true }).click();
            await page.waitForURL('**/home');
            await page.goto(fixture.base + '/web/#/details?id=' + fixture.seriesId);
            const panel = page.getByRole('region', { name: 'Watch order' });
            await panel.waitFor();
            const summary = panel.locator('summary.focusable');
            assert.equal(await panel.getByRole('tablist').count(), 0);
            await summary.click();
            const order = panel.getByRole('tabpanel', { name: 'Order', exact: true });
            const ova = order.getByRole('link', { name: 'Origins', exact: true });
            await ova.waitFor();
            assert.equal(await ova.getAttribute('href'), '#/details?id=' + fixture.ovaId);
            assert.match(await order.innerText(), /Watch sequence/);
            assert.match(await order.innerText(), /OVA\s+Prequel to Darker than Black: Gemini/);
            assert.equal(await order.getByText('Bonus', { exact: true }).count(), 0);
            await panel.getByRole('tab', { name: 'Branches', exact: true }).click();
            const branches = panel.getByRole('tabpanel', { name: 'Branches', exact: true });
            await branches.getByRole('link', { name: 'Bonus', exact: true }).waitFor();
            const tabRows = await panel.getByRole('tab').evaluateAll(tabs =>
                new Set(tabs.map(tab => tab.getBoundingClientRect().top)).size);
            assert.equal(tabRows, 1, 'All tabs fit in a single row beside the native poster');
            assert.equal(await branches.getByRole('heading', { name: 'Other storylines', exact: true }).count(), 0,
                'A release also listed in the route or optional branches does not create another storyline');
            assert.equal(await panel.evaluate(element => element.getBoundingClientRect().right <= innerWidth), true);
            if (fixture.output) {
                await panel.screenshot({ path: path.join(fixture.output, 'jellyfin-storylines-' + width + '.png') });
            }
            await panel.getByRole('tab', { name: 'Order', exact: true }).click();
            await ova.click();
            await page.waitForURL('**/details?id=' + fixture.ovaId);
            await panel.waitFor({ state: 'detached' });
            await page.close();
        }
        console.log('Desktop and mobile watch routes opened by keyboard, separated the bonus and linked to the native OVA season.');
    } finally {
        await browser.close();
    }
})().catch(error => { console.error(error); process.exitCode = 1; });
