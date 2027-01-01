const assert = require('node:assert/strict');
const path = require('node:path');
const fixture = JSON.parse(require('node:fs').readFileSync(0, 'utf8'));
const { chromium } = require(fixture.playwright);
const health = /\/RyokanCompanion\/Health(?:\?.*)?$/;

async function check(browser, mode, width, height) {
    const page = await browser.newPage({ viewport: { width, height } });
    page.setDefaultTimeout(15000);
    await page.goto(fixture.base + '/web/');
    await page.locator('#txtManualName').fill(fixture.username);
    await page.locator('#txtManualPassword').fill(fixture.password);
    await page.getByRole('button', { name: 'Sign In', exact: true }).click();
    await page.waitForURL('**/home');

    const settings = page.locator('#RyokanSettings');
    const refresh = settings.locator('#ryokanRefresh');
    const example = fixture.replacement ? 'Day · S2 E1' : fixture.metadata || 'The Journey';
    const section = fixture.replacement ? '#ryokanReplacements' : fixture.automatic ? '#ryokanChanges' : fixture.review ? '#ryokanReview' : '#ryokanRetry';
    const journey = settings.locator(section).locator('li').getByText(example).first();
    async function request(action, expected) {
        const [response] = await Promise.all([page.waitForResponse(health), action()]);
        assert.equal(response.request().method(), 'GET');
        assert.equal(response.status(), expected);
    }
    async function issueVisible() {
        await journey.waitFor({ state: 'attached' });
        const collapsed = settings.locator(section).locator('details:not([open])').filter({ hasText: example });
        if (await collapsed.count()) await collapsed.first().locator('summary').first().click();
        await journey.waitFor();
        assert.ok(await settings.evaluate(el => el.scrollWidth <= el.clientWidth + 1), mode + ' overflow');
    }

    await request(() => page.goto(fixture.base + '/web/#/configurationpage?name=RyokanCompanion'), 200);
    await settings.getByText('Ryokan Companion', { exact: true }).first().waitFor();
    await issueVisible();
    const issues = await settings.locator(section).innerText();
    assert.ok(issues.includes(example));
    if (fixture.replacement) {
        assert.match(issues, /Audio profile default · Subtitles profile default/);
        assert.match(issues, /Resume points kept/);
        assert.match(issues, /Same Jellyfin item/);
        assert.match(issues, /Transferred to a new Jellyfin item/);
        assert.equal(await settings.locator('#ryokanReview li').count(), 0);
        const summary = settings.locator(section).locator('summary');
        await summary.press('Enter');
        await journey.waitFor({ state: 'hidden' });
        assert.match(await summary.innerText(), /Using profile defaults/);
        await summary.press('Space');
        await journey.waitFor();
        await request(() => refresh.press('Enter'), 200);
        await journey.waitFor();
    } else if (fixture.automatic) {
        assert.match(issues, /Verified 1 replacement/);
        assert.match(issues, /Grouped 1 video/);
        assert.ok(await settings.locator('#ryokanChanges time[datetime]').count() >= 2);
        assert.equal(await settings.locator('#ryokanReview li').count(), 0);
    } else if (fixture.metadata) {
        assert.match(issues, /Synopsis/);
        assert.doesNotMatch(issues, /Additional genres/);
        const kept = settings.locator('#ryokanKept');
        if (await kept.locator('details:not([open])').count()) await kept.locator('summary').click();
        assert.match(await kept.innerText(), /No action needed/);
        assert.match(await kept.innerText(), /Additional genres/);
    } else if (fixture.review) assert.match(issues, /Compare provider IDs/);
    if (fixture.output) {
        const prefix = fixture.replacement ? 'Replacement-' : fixture.automatic ? 'Changes-' : fixture.review ? 'Review-' : 'Health-';
        await page.screenshot({ path: path.join(fixture.output, prefix + mode + '.png') });
    }

    // Fail only the next status read, then recover with the real Jellyfin endpoint.
    await page.route(health, route => route.fulfill({ status: 503 }), { times: 1 });
    await request(() => refresh.press('Enter'), 503);
    await settings.locator('#ryokanSummary').filter({ hasText: /could not|unable|unavailable|failed/i }).waitFor();
    assert.equal(await journey.count(), 0, 'Do not display stale franchise data after a failed request');
    assert.equal(await settings.locator('#ryokanChanges li').count(), 0);
    assert.equal(await settings.locator('#ryokanReplacements li').count(), 0);
    await request(() => refresh.press('Space'), 200);
    await issueVisible();
    await page.close();
}

(async () => {
    const browser = await chromium.launch();
    try {
        await check(browser, 'desktop', 1440, 960);
        await check(browser, 'phone', 390, 844);
        console.log('Checked Companion settings, keyboard refresh and error recovery on desktop and phone.');
    } finally {
        await browser.close();
    }
})().catch(error => { console.error(error); process.exitCode = 1; });
