// RYOKAN_PLAYWRIGHT_MODULE=/path/to/playwright-core/index.mjs cargo test --lib --features test-support first_watch_browser -- --ignored
import assert from 'node:assert/strict';
import { pathToFileURL } from 'node:url';
const { chromium } = await import(pathToFileURL(process.env.RYOKAN_PLAYWRIGHT_MODULE).href);
const origin = process.argv[2];
assert.match(origin, /^http:\/\/127\.0\.0\.1:\d+$/);
// Keep the app's normal stylesheet cache and cross-document transitions.
const browser = await chromium.launch({
    executablePath: process.env.RYOKAN_CHROME_BIN,
    headless: true,
    args: ['--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1'],
});
const page = await browser.newPage();
const errors = [];
page.on('pageerror', error => errors.push(error.stack || error.message));
page.on('request', request => assert.equal(new URL(request.url()).origin, origin));
page.setDefaultTimeout(5000);
const selected = () => page.locator('#add-anime-selected').evaluate(form => new FormData(form).getAll('release'));
const choice = id => page.locator('input[name="release"][value="' + id + '"]');
async function navigate(link) {
    await link.click();
    await page.waitForLoadState('load');
    await page.evaluate(() => document.activeViewTransition?.finished);
}
const review = page.locator('#discover-selection-review');
async function checkLayout(name) {
    const width = page.viewportSize().width;
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), width, name);
    const dir = process.env.RYOKAN_FIRST_WATCH_SCREENSHOTS;
    if (dir) await page.screenshot({path: dir + '/' + name + '-' + width + '.png', fullPage: true});
}
try {
    for (const width of [1366, 390]) {
        await page.setViewportSize({ width, height: 820 });
        await page.goto(origin + '/discover?franchise_id=80504');
        const starts = page.locator('.discover-start a');
        assert.equal(await starts.count(), 1);
        await starts.press('Enter');
        await page.waitForURL(/#discover-release-80501$/);
        await checkLayout('starting-point');
        await navigate(page.locator('.discover-release-toolbar a[href*="select=true"]'));
        assert.deepEqual(await selected(), []);
        await choice(80502).check();
        assert.deepEqual(await selected(), ['80502']);
        await navigate(page.getByRole('link', {name:'Cancel'}));
        await page.getByRole('heading', {name:'Start here'}).waitFor();
        await page.goto(origin + '/discover?franchise_id=80602');
        assert.equal(await starts.count(), 2);
        await checkLayout('alternatives');
        await navigate(page.locator('.discover-release-toolbar a[href*="select=true"]'));
        assert.deepEqual(await selected(), []);
        await choice(80601).check();
        await choice(80602).check();
        assert.deepEqual((await selected()).sort(), ['80601', '80602']);
        await checkLayout('alternative-selection');
        await page.goto(origin + '/discover?franchise_id=80104');
        const opened = page.locator('.watch-path[open]');
        await opened.getByText('Opened release').waitFor();
        assert.match(await opened.innerText(), /Reboot Finale/);
        await checkLayout('storylines');
        await navigate(page.locator('.discover-release-toolbar a[href*="select=true"]'));
        assert.deepEqual(await selected(), []);
        await choice(80104).check();
        await page.locator('.watch-path:not([open]) > summary').first().press('Enter');
        await choice(80101).check();
        assert.deepEqual(await selected(), ['80104', '80101']);
        await checkLayout('storyline-review');
        await navigate(page.getByRole('link', {name:'Cancel'}));
        await opened.getByText('Opened release').waitFor();
        await page.goto(origin + '/discover?franchise_id=112151');
        await page.getByText('Choose one version', { exact:true }).waitFor();
        await navigate(page.getByRole('link', {name:'Review additions'}).first());
        await review.waitFor();
        const version = () => page.locator('#add-anime-selected').evaluate(form => new FormData(form).get('adaptation'));
        assert.equal(await version(), '129874');
        assert.equal(await review.locator('li').count(), 6);
        await page.locator('#watch-choice-112151').check();
        assert.equal(await version(), '112151');
        assert.equal(await review.locator('li').count(), 6);
        assert.equal(await review.locator('li').nth(1).locator('a').textContent(), 'Mugen Train');
        await page.locator('#discover-release-112151').evaluate(row => Promise.all(row.getAnimations().map(anim => anim.finished)));
        await checkLayout('adaptations');
        await page.getByLabel('Skip this step for now').check();
        assert.equal(await version(), '');
        assert.equal(await review.locator('li').count(), 5);
        assert.doesNotMatch(await review.innerText(), /Mugen Train/);
        await navigate(page.getByRole('link', {name:'Cancel'}));
        await page.goto(origin + '/discover?franchise_id=70102');
        await page.getByText('Suggested order', {exact:true}).waitFor();
        assert.equal(await page.locator('.first-watch-step').count(), 3);
        await checkLayout('suggested');
        await navigate(page.getByRole('link', {name:'Review additions'}).first());
        await review.waitFor();
        assert.deepEqual(await selected(), ['70103', '70102']);
        await page.locator('.first-watch-extras summary').press('Enter');
        await choice(70104).check();
        assert.deepEqual(await selected(), ['70103', '70104', '70102']);
        await checkLayout('suggested-review');
        await navigate(page.getByRole('link', {name:'Cancel'}));
        await page.getByText('Suggested order', {exact:true}).waitFor();
        await page.goto(origin + '/discover?franchise_id=11757');
        assert.equal(await page.locator('.first-watch-step').count(), 5);
        assert.equal(await page.locator('.first-watch-extras[open]').count(), 0);
        await checkLayout('sao');
        await navigate(page.getByText('All releases', { exact: true }));
        await page.getByText('Unlisted crossover', { exact: true }).first().waitFor();
        await navigate(page.getByRole('link', {name:'Add releases', exact:true}));
        assert.deepEqual(await selected(), []);
        await navigate(page.getByRole('link', {name:'Cancel'}));
        assert.equal(new URL(page.url()).searchParams.get('order'), 'formats');
        await navigate(page.getByText('First watch', { exact: true }));
        await navigate(page.getByRole('link', {name:'Review additions'}).first());
        await review.waitFor();
        assert.deepEqual(await selected(), ['11757', '20594', '21403', '100182', '108759', '114308']);
        const extras = page.locator('.first-watch-extras').first();
        await extras.locator('summary').press('Enter');
        await choice(140999).check();
        assert.match(await review.innerText(), /Watch Aria/);
        await choice(124140).check();
        assert.doesNotMatch(await review.innerText(), /Watch Aria/);
        await checkLayout('progressive');
        await extras.locator('summary').click();
        await review.getByRole('link', {name:/Scherzo/}).click();
        assert.equal(await choice(140999).isVisible(), true);
        await navigate(page.getByRole('link', {name:'Cancel'}));
        await page.locator('.first-watch').waitFor();
        await page.goto(origin + '/discover?franchise_id=21355');
        await checkLayout('rezero');
        await navigate(page.getByRole('link', {name:'Review additions'}).first());
        await review.waitFor();
        assert.deepEqual(await selected(), ['21355', '108632', '119661', '163134', '189046']);
        await choice(21355).uncheck();
        await page.locator('.first-watch-extras summary').click();
        await choice(100049).check();
        assert.deepEqual(await selected(), ['100049', '108632', '119661', '163134', '189046']);
        assert.doesNotMatch(await review.innerText(), /TV broadcast/);
        await checkLayout('rezero-selection');
        for (const id of await selected()) await choice(id).uncheck();
        assert.equal(await page.getByRole('button', {name:'Add selected releases'}).isDisabled(), true);
        await navigate(page.getByRole('link', {name:'Cancel'}));
        await page.getByRole('link', {name:'Review additions'}).first().waitFor();
    }
    assert.deepEqual(errors, []);
} finally {
    await browser.close();
}
