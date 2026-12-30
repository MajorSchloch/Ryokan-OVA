// Set RYOKAN_PLAYER_BROWSER to Playwright's index.mjs and run the
// authenticated_preview_tracks_timeline Rust test with an H.264-capable browser.
import assert from 'node:assert/strict';
import { pathToFileURL } from 'node:url';
const { chromium } = await import(pathToFileURL(process.env.RYOKAN_PLAYWRIGHT_MODULE).href);
const url = new URL(process.argv[2]);
assert.equal(url.hostname, '127.0.0.1');
const browser = await chromium.launch({executablePath: process.env.RYOKAN_CHROME_BIN, headless: true});
const page = await browser.newPage();
const snapshots = process.env.RYOKAN_PLAYER_SNAPSHOTS;
const failures = [], previews = [], writes = [];
page.on('pageerror', error => failures.push(error.message));
page.on('request', request => {
    if (request.method() !== 'GET') writes.push(request.method());
    if (request.url().includes('/preview/')) previews.push(new URL(request.url()));
});
await page.context().addCookies([{url: url.origin, name:'session',value:process.env.RYOKAN_TEST_COOKIE.slice(8)}]);
await page.route('**/*', route => new URL(route.request().url()).origin === url.origin ? route.continue() : route.abort());
page.setDefaultTimeout(20000);
const click = selector => page.locator(selector).click();
const videos = '.edition-screen:not([hidden]) video';
const seek = async seconds => page.locator('[data-seek]').evaluate((el, t) => {
    el.value = String(t);
    el.dispatchEvent(new Event('input'));
    el.dispatchEvent(new Event('change'));
}, seconds);
const ready = () => page.waitForFunction(() => /same timeline|Endings aligned/.test(document.querySelector('[data-message]').textContent));
const snapshot = name => snapshots && page.screenshot({path:snapshots + '/' + name + '.png',fullPage:true});
try {
    await page.setViewportSize({width:1320,height:940});
    await page.goto(url.href);
    await page.locator('[data-play]').waitFor();
    assert.equal(previews.length, 0);
    assert.equal(await page.locator(videos).count(),2);
    await click('[data-play]');
    await page.waitForFunction(() => [...document.querySelectorAll('.edition-screen:not([hidden]) video')].every(v => v.currentTime > .2 && !v.paused));
    await click('[data-play]');
    await click('[data-screen="candidate"]:visible [data-listen]');
    assert.deepEqual(await page.locator(videos).evaluateAll(vs => vs.map(v => v.muted)),[true,false]);
    await click('[data-file="candidate"]:visible [data-audio][value="2"]');
    await ready();
    assert.ok(previews.some(r => r.searchParams.get('audio') === '2'));
    await click('[data-file="current"] [data-subtitle][value="3"]');
    await page.waitForFunction(() => document.querySelector('video').textTracks[0].activeCues?.[0]?.text.includes('First dialogue'));
    await seek(13.5);
    await ready();
    let times = await page.locator(videos).evaluateAll(vs => vs.map(v => v.currentTime));
    assert.ok(times.every(t => Math.abs(t-1.5) < .15),String(times));
    assert.ok(previews.some(r => Number(r.searchParams.get('at')) === 12));
    await page.waitForFunction(() => document.querySelector('video').textTracks[0].activeCues?.[0]?.text.includes('First dialogue'));
    await snapshot('desktop');
    await click('[data-file="current"] [data-subtitle][value=""]');
    await page.waitForFunction(() => !document.querySelector('video').textTracks[0].cues.length);
    await seek(11.5);
    await ready();
    await click('[data-play]');
    await page.waitForFunction(() => Number(document.querySelector('[data-seek]').value) >= 12.5);
    await click('[data-play]');
    times = await page.locator(videos).evaluateAll(vs => vs.map(v => v.currentTime));
    assert.ok(Math.abs(times[0]-times[1]) < .2);
    await seek(33);
    await ready();
    assert.equal(await page.locator('[data-screen="candidate"]:visible [data-overlay]').textContent(),'End of file');
    await click('[data-play]');
    await page.getByText('End of comparison.').waitFor();
    assert.ok(!previews.some(r => Number(r.searchParams.get('at')) >= 36));
    await click('[data-end]');
    await ready();
    assert.ok(await page.locator('[data-align]').isChecked());
    assert.equal(await page.locator('[data-screen="current"] [data-clock]').textContent(),'0:13');
    await click('[data-file="current"] [data-subtitle][value="3"]');
    await page.waitForFunction(() => document.querySelector('video').textTracks[0].activeCues?.length);
    await click('[data-candidate]:last-child');
    await ready();
    assert.equal(await page.locator('[data-file="candidate"]:visible').count(),1);
    const reviewId = await page.locator('[data-candidate][aria-pressed=true]').getAttribute('data-candidate');
    assert.ok(previews.some(r => r.pathname.endsWith('/' + reviewId + '/preview/current/captions')));
    await click('[data-align]');
    await ready();
    await seek(1);
    await ready();
    await click('[data-file="current"] [data-subtitle][value^="s"]');
    await page.waitForFunction(() => document.querySelector('video').textTracks[0].activeCues?.[0]?.text.includes('Guten Morgen'));
    await page.locator('[data-seek]').evaluate(el => {
        el.value = '2';
        el.dispatchEvent(new Event('input'));
        el.dispatchEvent(new Event('pointercancel'));
    });
    await ready();
    await click('[data-play]');
    await page.waitForFunction(() => Number(document.querySelector('[data-seek]').value) >= 2.3);
    await click('[data-file="candidate"]:visible .btn-primary');
    await page.locator('#ryokan-confirm-modal').waitFor();
    await click('#ryokan-confirm-no');
    assert.ok(await page.locator(videos).evaluateAll(vs => vs.every(v => v.paused)));
    assert.equal(writes.length,0);
    await page.setViewportSize({width:390,height:844});
    await page.locator('.edition-stage').evaluate(el => el.scrollIntoView({block:'center'}));
    if (snapshots) await page.screenshot({path:snapshots+'/mobile.png'});
    assert.ok(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
    await page.route('**/preview/**', r => r.fulfill({status:409,body:'changed'}));
    await seek(15);
    await page.getByText('Review or file changed. Reload this comparison.').waitFor();
    assert.deepEqual(failures,[]);
    assert.deepEqual(writes,[]);
} catch (error) {
    console.error(await page.locator(videos).evaluateAll(vs => vs.map(v => ({
        time:v.currentTime, cues:Array.from(v.textTracks[0].cues ?? [], c => [c.startTime,c.endTime,c.text])
    }))));
    console.error(failures, await page.locator('[data-message], [data-caption-message]').allTextContents());
    await snapshot('failed');
    throw error;
} finally {
    await browser.close();
}
