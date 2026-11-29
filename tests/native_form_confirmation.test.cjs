// Run with: node --test tests/native_form_confirmation.test.cjs
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../static/js/base.js'), 'utf8');
const confirmCode = source.slice(source.indexOf('function ryokanConfirmFromAttrs'),
    source.indexOf('// The element an `htmx:after:swap` event swapped.'));
const tick = () => new Promise(resolve => setImmediate(resolve));

function environment() {
    const listeners = new Map(), ready = [], dialogs = [];
    class Form {
        constructor({ title, boosted = false, htmxVerb = false, marker = null }) {
            this.title = title;
            this._htmx = { boosted };
            this.htmxVerb = htmxVerb;
            this.isConnected = true;
            this.submissions = 0;
            this.marker = marker;
            this.sentConfirmation = false;
        }
        matches(selector) {
            if (selector === 'form[data-ryokan-confirm-title]') return !!this.title;
            return this.htmxVerb;
        }
        hasAttribute(name) { return name === 'data-ryokan-confirm-title' && !!this.title; }
        getAttribute(name) { return this.hasAttribute(name) ? this.title : null; }
        querySelector(selector) {
            assert.equal(selector, 'input[data-ryokan-confirmed]');
            return this.marker;
        }
        submit() {
            this.submissions += 1;
            this.sentConfirmation = this.marker?.disabled === false;
        }
    }
    const window = {
        addEventListener(type, fn) { if (type === 'DOMContentLoaded') ready.push(fn); },
        ryokanConfirm(opts) { return new Promise(resolve => dialogs.push({ opts, resolve })); },
    };
    const document = {
        addEventListener(type, fn) {
            if (!listeners.has(type)) listeners.set(type, []);
            listeners.get(type).push(fn);
        },
        querySelectorAll() { return []; },
        body: { addEventListener() {} },
    };
    const context = vm.createContext({ document, window, HTMLFormElement: Form });
    const loadScript = () => vm.runInContext(confirmCode, context);
    loadScript();
    ready.forEach(fn => fn());
    const submit = target => {
        const event = { target, defaultPrevented: false, preventDefault() { this.defaultPrevented = true; } };
        for (const fn of listeners.get('submit') || []) fn(event);
        return event.defaultPrevented;
    };
    return { Form, dialogs, loadScript, submit };
}

test('a native form inserted after DOMContentLoaded waits for one explicit confirmation', async () => {
    const { Form, dialogs, loadScript, submit } = environment();
    // Boosted navigation inserts the form and can execute base.js again.
    const marker = { disabled: true };
    const form = new Form({ title: 'Replace this episode?', marker });
    loadScript();
    assert.equal(submit(form), true, 'browser submit must be canceled before confirmation');
    assert.equal(submit(form), true, 'repeat submissions must still wait for the open dialog');
    assert.equal(dialogs.length, 1);
    assert.equal(dialogs[0].opts.title, 'Replace this episode?');
    assert.equal(marker.disabled, true);
    dialogs[0].resolve({ ok: false });
    await tick();
    assert.equal(form.submissions, 0);

    assert.equal(submit(form), true);
    dialogs[1].resolve({ ok: true });
    await tick();
    assert.equal(form.submissions, 1);
    assert.equal(form.sentConfirmation, true);
    assert.equal(marker.disabled, true);
});

test('ordinary and HTMX-driven forms retain their submit paths', () => {
    const { Form, dialogs, submit } = environment();
    assert.equal(submit(new Form({})), false);
    assert.equal(submit(new Form({ title: 'Confirm', boosted: true })), false);
    assert.equal(submit(new Form({ title: 'Confirm', htmxVerb: true })), false);
    assert.equal(dialogs.length, 0);
});

test('a confirmation cannot submit a form removed by navigation', async () => {
    const { Form, dialogs, submit } = environment();
    const form = new Form({ title: 'Replace this episode?' });
    assert.equal(submit(form), true);
    form.isConnected = false;
    dialogs[0].resolve({ ok: true });
    await tick();
    assert.equal(form.submissions, 0);
});

test('Enter on the focused Cancel button does not approve the modal', async () => {
    const nodes = new Map();
    const keyHandlers = [];
    const window = {};
    const document = {
        getElementById(id) {
            if (!nodes.has(id)) {
                const listeners = {};
                nodes.set(id, {
                    style: {},
                    classList: { toggle() {} },
                    addEventListener(type, fn) { listeners[type] = fn; },
                    focus() { document.activeElement = this; },
                    click() { listeners.click(); },
                });
            }
            return nodes.get(id);
        },
        addEventListener(type, fn) { if (type === 'keydown') keyHandlers.push(fn); },
    };
    const modalCode = source.slice(0, source.indexOf('(function () {\n    // In-app replacement for browser alert()'));
    vm.runInNewContext(modalCode, { window, document, setTimeout(fn) { fn(); } });

    const result = window.ryokanConfirm({ noLabel: 'Cancel' });
    assert.equal(document.activeElement, document.getElementById('ryokan-confirm-no'));
    for (const fn of keyHandlers) fn({ key: 'Enter', target: document.activeElement });
    document.activeElement.click(); // Native button activation after keydown.
    assert.equal((await result).ok, false);
});
