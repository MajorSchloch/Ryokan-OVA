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
            const toggle = panel.getByText('Watch sequence', { exact: true });
            assert.equal(await panel.locator('.ryokan-guide-order').getAttribute('open'), null);
            await toggle.focus();
            await page.keyboard.press('Enter');
            const section = panel.locator('.ryokan-guide-order');
            const ova = section.getByRole('link', { name: 'Darker than Black: Origins', exact: true });
            assert.match(await section.innerText(), /OVA\s+Prequel to Darker than Black: Gemini/);
            assert.equal(await section.getByText('Darker than Black: Bonus').count(), 0);
            await panel.getByText('Optional branches', { exact: true }).click();
            await panel.getByRole('link', { name: 'Darker than Black: Bonus', exact: true }).waitFor();
            assert.equal(await panel.evaluate(element => element.getBoundingClientRect().right <= innerWidth), true);
            if (fixture.output) {
                await panel.screenshot({ path: path.join(fixture.output, 'jellyfin-storylines-' + width + '.png') });
            }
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
