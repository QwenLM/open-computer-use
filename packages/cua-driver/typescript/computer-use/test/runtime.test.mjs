import assert from 'node:assert/strict';
import { test } from 'node:test';
import { ComputerUse } from '../index.js';
import { createCua } from '../runtime.js';
import { documentation } from '../documentation.js';
function fixture() {
  const calls = []; const written = []; const images = [];
  const computer = new ComputerUse({ callTool(name, raw) {
    const args = JSON.parse(raw); calls.push([name, args]);
    return { text: name.startsWith('get_') ? 'driver-rendered state [1]' : 'Sent but not confirmed.',
      structuredJson: JSON.stringify({ app: 'org.fixture', name: 'Fixture' }),
      images: name.includes('screenshot') ? [{ mimeType: 'image/png', dataBase64: 'AQ==' }] : [],
    };
  } });
  return { cua: createCua({ write: (x) => written.push(x), emitImage: (x) => images.push(x) }, { computer }), calls, written, images };
}
test('getApp emits its one native full AX result; observations forward driver text unchanged', async () => {
  const f = fixture(); const app = await f.cua.getApp('Fixture');
  assert.deepEqual(f.calls, [['get_app', { app: 'Fixture', deliver: true }]]);
  assert.deepEqual(f.written, ['driver-rendered state [1]']); assert.equal(f.images.length, 0);
  assert.equal(await app.getAXState({ forceFull: true, maxTextChars: 20000, emit: false }), 'driver-rendered state [1]');
  assert.deepEqual(f.calls.at(-1), ['get_ax_state', { app: 'org.fixture', force_full: true, max_text_chars: 20000, deliver: false }]);
  assert.equal(f.written.length, 1);
});
test('getApp forwards AX observation options, not caller-supplied session or delivery controls', async () => {
  const f = fixture();
  await f.cua.getApp('Fixture', {
    emit: false, forceFull: true, maxTextChars: 24000, maxElements: 100, maxDepth: 9,
    session: 'other', deliver: true,
  });
  assert.deepEqual(f.calls, [['get_app', {
    app: 'Fixture', deliver: false, force_full: true, max_text_chars: 24000, max_elements: 100, max_depth: 9,
  }]]);
  assert.deepEqual(f.written, []);
});
test('screenshot-only is a distinct native operation and actual MIME is preserved', async () => {
  const f = fixture(); const app = await f.cua.getApp('Fixture');
  await app.getScreenshot();
  assert.deepEqual(f.calls.at(-1), ['get_screenshot', { app: 'org.fixture', deliver: true }]);
  assert.deepEqual(f.images, ['data:image/png;base64,AQ==']);
  await app.getAXStateAndScreenshot({ emit: false, maxTextChars: 24000, forceFull: true });
  assert.deepEqual(f.calls.at(-1), ['get_ax_state_and_screenshot', { app: 'org.fixture', deliver: false, max_text_chars: 24000, force_full: true }]);
  assert.equal(f.images.length, 1);
});
test('actions return void, preserve advisories and send once with click modifiers', async () => {
  const f = fixture(); const app = await f.cua.getApp('Fixture');
  assert.equal(await app.click(1, { key: ['shift'] }), undefined);
  assert.deepEqual(f.calls.at(-1), ['click', { app: 'org.fixture', element: 1, key: ['shift'] }]);
  assert.match(f.written.at(-1), /Sent but not confirmed: Fixture:.*Observe before retrying/);
  assert.equal(f.calls.length, 2);
});
test('documentation is platform-specific and includes generated tool descriptions', () => {
  assert.match(documentation('linux'), /only X11/);
  assert.match(documentation('darwin'), /macOS/);
  assert.match(documentation('darwin'), /getAXStateAndScreenshot/);
  assert.match(documentation('darwin'), /cua\.desktop\.keyDown/);
  assert.doesNotMatch(documentation('darwin'), /app\.desktop\./);
});

test('desktop calls use explicit scope, serialize, return void and dispose the owning session', async () => {
  const f = fixture();
  await f.cua.desktop.getScreenshot();
  assert.deepEqual(f.calls[0], ['get_screenshot', { scope: 'desktop' }]);
  assert.equal(await f.cua.desktop.click({ x: 15, y: 32 }, { key: 'ctrl' }), undefined);
  assert.deepEqual(f.calls[1], ['click', { key: 'ctrl', x: 15, y: 32, scope: 'desktop' }]);
  await f.cua.desktop.keyDown('shift');
  await f.cua.desktop.keyUp('shift');
  assert.deepEqual(f.calls.slice(-2), [['key_down', { key: 'shift', scope: 'desktop' }], ['key_up', { key: 'shift', scope: 'desktop' }]]);
  await f.cua[Symbol.asyncDispose]();
  await assert.rejects(f.cua.desktop.keyDown('shift'), /closed/);
});

test('browser facade returns repository handles unchanged, requires unique URLs, and cleans up', async () => {
  const written = []; const navigated = []; let closed = 0;
  const tab = { id: 'tab-1', playwright: { domSnapshot: async () => 'DOM' }, goto: async (url) => navigated.push(url) };
  const browser = { browserId: 'chrome-1', documentation: async () => 'BROWSER DOC', tabs: {
    list: async () => [{ id: 'tab-1', url: 'https://example.com' }, { id: 'tab-2', url: 'https://example.com' }],
    get: async (id) => { assert.equal(id, 'tab-1'); return tab; }, new: async () => tab,
  } };
  const browserModule = { setupBrowserRuntime: async () => ({ browsers: {
    list: async () => [{ id: 'chrome-1', name: 'Chrome' }], get: async () => browser,
  } }), closeBrowserRuntime: async () => { closed++; } };
  const cua = createCua({ write: (value) => written.push(value) }, { browserModule });
  assert.equal(await cua.getBrowser('Chrome'), browser);
  assert.equal(await cua.getBrowser({ id: 'chrome-1' }), browser);
  assert.equal(written.filter((text) => text === 'BROWSER DOC').length, 1);
  await assert.rejects(cua.getTab({ url: 'https://example.com' }), /found 2/);
  assert.equal(await cua.getTab('tab-1', { browser: 'Chrome' }), tab);
  assert.equal(written.at(-1), 'DOM');
  assert.equal(await cua.createBrowserTab('Chrome', 'https://example.org'), tab);
  assert.deepEqual(navigated, ['https://example.org']);
  await cua[Symbol.asyncDispose](); assert.equal(closed, 1);
  await assert.rejects(cua.getBrowser('Chrome'), /closed/);
});

test('browser facade gives actionable empty-inventory error and supports opt-out gating', async () => {
  const written = [];
  let loaded = 0;
  const emptyModule = {
    setupBrowserRuntime: async () => {
      loaded++;
      return { browsers: { list: async () => [], get: async () => { throw new Error('unexpected'); } } };
    },
    closeBrowserRuntime: async () => {},
  };
  const cuaEmpty = createCua({ write: (value) => written.push(value) }, { browserModule: emptyModule });
  await assert.rejects(
    cuaEmpty.getBrowser(),
    (error) =>
      error.message.includes('Available browsers: []') &&
      error.message.includes('Qwen Chrome extension') &&
      error.message.includes('createBrowserTab() cannot launch') &&
      !error.message.includes('Select one exact browser ID or name'),
  );
  await assert.rejects(cuaEmpty.createBrowserTab(undefined, 'https://example.com'), /Available browsers: \[\]/);
  assert.equal(loaded, 1);

  const multiModule = {
    setupBrowserRuntime: async () => ({
      browsers: {
        list: async () => [{ id: 'chrome:1', name: 'Chrome · Work' }, { id: 'chrome:2', name: 'Edge · Personal' }],
        get: async () => { throw new Error('unexpected'); },
      },
    }),
    closeBrowserRuntime: async () => {},
  };
  const cuaMulti = createCua({ write() {} }, { browserModule: multiModule });
  await assert.rejects(cuaMulti.getBrowser(), /Select one exact browser ID or name\. Available browsers:/);

  let disabledLoads = 0;
  const cuaDisabled = createCua(
    { write: (value) => written.push(value) },
    {
      browserEnabled: false,
      browserModule: {
        setupBrowserRuntime: async () => { disabledLoads++; throw new Error('must not load'); },
        closeBrowserRuntime: async () => {},
      },
    },
  );
  const disabledDoc = cuaDisabled.rewriteDocumentation();
  assert.doesNotMatch(disabledDoc, /getBrowser|getTab|createBrowserTab/);
  assert.match(disabledDoc, /## Desktop\n/);
  await assert.rejects(cuaDisabled.getBrowser(), /QWEN_CUA_DISABLE_BROWSER/);
  await assert.rejects(cuaDisabled.getTab('tab-1'), /QWEN_CUA_DISABLE_BROWSER/);
  await assert.rejects(cuaDisabled.createBrowserTab(), /QWEN_CUA_DISABLE_BROWSER/);
  assert.equal(disabledLoads, 0);
});

test('disposing during a lazy browser import prevents a late browser connection', async () => {
  let resolveModule; let connected = 0;
  const pending = new Promise((resolve) => { resolveModule = resolve; });
  const cua = createCua({ write() {} }, { browserModule: pending });
  const selection = cua.getBrowser('Chrome');
  await cua[Symbol.asyncDispose]();
  resolveModule({ setupBrowserRuntime() { connected++; throw new Error('must not connect'); } });
  await assert.rejects(selection, /closed/);
  assert.equal(connected, 0);
});

function cellFixture() {
  const calls = [], written = [], images = [], hooks = [];
  const controller = new AbortController();
  const signal = controller.signal;
  let cell = { id: 'one', droppedTags: [] };
  let failureCode;
  const runtime = {
    signal,
    write(value, meta) { written.push({ value, meta }); },
    emitImage(value, meta) { images.push({ value, meta }); },
    [Symbol.for('qwen.nodeRepl.cellEnd')](fn) { hooks.push(fn); },
    get [Symbol.for('qwen.nodeRepl.cell')]() { return cell; },
  };
  const computer = new ComputerUse({ callTool(name, raw, opts) {
    const args = JSON.parse(raw); calls.push({ name, args, opts });
    if (name === 'get_screenshot') assert.equal(args.force_full, undefined, 'native screenshots do not accept force_full');
    if (failureCode) return { isError: true, text: failureCode, structuredJson: JSON.stringify({ code: failureCode, sent: false, delivery: 'not_delivered', retry: 'safe' }) };
    if (name === 'wait_for') return { text: 'met after 25 ms', structuredJson: JSON.stringify({ met: true, elapsed_ms: 25 }) };
    const app = args.app === 'Other' ? 'other' : 'fixture';
    return {
      text: name.startsWith('get_') ? 'FULL AX' : args.wait_for ? 'wait result' : 'click(1): delivery not confirmed',
      images: name.includes('screenshot') ? [{ mimeType: 'image/png', dataBase64: 'AQID' }] : [],
      structuredJson: JSON.stringify({ app, name: app, ...(args.wait_for ? { wait: { met: true }, advisory: 'click(1): delivery not confirmed (wait condition met)' } : {}) }),
    };
  } });
  return { cua: createCua(runtime, { computer }), runtime, calls, written, images, signal, controller,
    setError(code) { failureCode = code; },
    end() { for (const hook of hooks) hook(); },
    next(droppedTags = []) { cell = { id: cell.id + 'x', droppedTags }; },
    clear() { written.length = 0; images.length = 0; },
  };
}

test('hidden binding and observations send deliver:false and return exact bytes or combined state', async () => {
  const f = cellFixture();
  const app = await f.cua.getApp('Fixture', { emit: false });
  assert.equal(f.calls[0].args.deliver, false);
  assert.equal(f.written.length, 0);
  assert.deepEqual(await app.getScreenshot({ emit: false }), new Uint8Array([1, 2, 3]));
  assert.deepEqual(await app.getAXStateAndScreenshot({ emit: false }), { state: 'FULL AX', screenshot: new Uint8Array([1, 2, 3]) });
  assert.deepEqual(await f.cua.desktop.getScreenshot({ emit: false }), new Uint8Array([1, 2, 3]));
  assert.equal(f.written.length + f.images.length, 0);
  await app.getAXState();
  assert.equal(f.calls.at(-1).args.deliver, true);
  assert.deepEqual(f.written[0].meta, { tag: { source: 'cua.state', app: 'fixture' } });
});

test('forty advisories across apps merge once, survive hidden observation, and flush before display', async () => {
  const f = cellFixture(); const app = await f.cua.getApp('Fixture');
  const other = await f.cua.getApp('Other'); f.clear();
  await other.click(1);
  for (let i = 1; i < 40; i++) await app.click(1);
  await app.getAXState({ emit: false });
  assert.equal(f.written.length, 0);
  await app.getAXState();
  assert.equal(f.written.length, 2);
  assert.match(f.written[0].value, /other: click\(1\).*fixture: click\(1\).*and 35 more.*The state below/);
  assert.equal(f.written[1].value, 'FULL AX');
  f.end(); assert.equal(f.written.length, 2);
});

test('advisories flush before any CUA error and at cell end without leaking into the next cell', async () => {
  const f = cellFixture(); const app = await f.cua.getApp('Fixture'); f.clear();
  await app.click(1); f.end();
  assert.match(f.written[0].value, /Observe before retrying/);
  f.next(); f.clear(); f.end(); assert.equal(f.written.length, 0);
  await app.click(1); f.setError('refused');
  await assert.rejects(f.cua.getState(), (error) => error.delivery === 'not_delivered' && error.retry === 'safe' && error.sent === false);
  assert.equal(f.written.length, 1);
  assert.match(f.written[0].value, /fixture: click/);
});

test('deduplicates displayed screenshots only within their cell, while returning bytes', async () => {
  const f = cellFixture(); const app = await f.cua.getApp('Fixture'); f.clear();
  const bytes = await app.getScreenshot();
  await f.runtime.emitImage(bytes);
  assert.equal(f.images.length, 1);
  assert.equal(f.written.at(-1).value, '(image already shown)');
  f.end(); f.next();
  await app.getScreenshot(); assert.equal(f.images.length, 2);
  f.end(); f.next(); f.clear();
  const hidden = await app.getScreenshot({ emit: false });
  await f.runtime.emitImage(hidden); assert.equal(f.images.length, 1);
});

test('truncation feedback forces the next displayed AX observation even after a hidden read or screenshot', async () => {
  const f = cellFixture(); const app = await f.cua.getApp('Fixture');
  f.end(); f.next([{ source: 'cua.state', app: 'fixture' }]);
  await app.getAXState({ emit: false });
  assert.equal(f.calls.at(-1).args.force_full, undefined);
  await app.getScreenshot();
  assert.equal(f.calls.at(-1).args.force_full, undefined);
  await app.getAXState(); assert.equal(f.calls.at(-1).args.force_full, true);
  await app.getAXState(); assert.equal(f.calls.at(-1).args.force_full, undefined);
  f.end(); f.next([{ source: 'cua.state', app: 'fixture' }]);
  await f.cua.getApp('Fixture', { emit: false });
  f.clear(); f.setError('invalid_arguments');
  await assert.rejects(f.cua.getApp('Fixture', { maxTextChars: 511 }), { code: 'invalid_arguments', sent: false });
  assert.deepEqual(f.calls.at(-1).args, { app: 'Fixture', deliver: true, force_full: true, max_text_chars: 511 });
  assert.equal(f.written.length, 0);
  f.setError();
  await f.cua.getApp('Fixture', { forceFull: false, maxTextChars: 24000 });
  assert.deepEqual(f.calls.at(-1).args, { app: 'Fixture', deliver: true, force_full: true, max_text_chars: 24000 });
  await app.getAXState(); assert.equal(f.calls.at(-1).args.force_full, undefined);
});

test('waitFor remains quiet and action wait options preserve the advisory facts', async () => {
  const f = cellFixture(); const app = await f.cua.getApp('Fixture'); f.clear();
  assert.deepEqual(await app.waitFor({ text: 'Saved' }, { timeoutMs: 300 }), { met: true, elapsedMs: 25 });
  assert.deepEqual(f.calls.at(-1).args, { app: 'fixture', condition: { text: 'Saved' }, timeout_ms: 300 });
  assert.equal(f.calls.at(-1).opts.signal, f.signal);
  assert.equal(f.written.length, 0);
  await app.click(1, { waitFor: { surface: 'dialog' }, waitTimeoutMs: 800 });
  assert.deepEqual(f.calls.at(-1).args.wait_for, { condition: { surface: 'dialog' }, timeout_ms: 800 });
  assert.equal(f.calls.at(-1).opts, undefined);
  f.end();
  assert.match(f.written[0].value, /wait condition met/);
  assert.doesNotMatch(f.written[0].value, /wait result/);
});

test('an action error keeps its structured delivery fields and flushes that action advisory', async () => {
  const written = [];
  const structured = { code: 'call_cancelled', sent: true, delivery: 'delivered_unverified', retry: 'unsafe', advisory: 'click(1): delivery not confirmed' };
  const computer = new ComputerUse({ callTool(name) {
    return name === 'get_app'
      ? { text: 'AX', structuredJson: JSON.stringify({ app: 'fixture', name: 'Fixture' }) }
      : { isError: true, text: 'Original cancellation', structuredJson: JSON.stringify(structured) };
  } });
  const cua = createCua({ write(value) { written.push(value); }, [Symbol.for('qwen.nodeRepl.cellEnd')]() {} }, { computer });
  const app = await cua.getApp('Fixture');
  await assert.rejects(app.click(1), (error) => error.message === 'Original cancellation' && error.code === structured.code && error.delivery === structured.delivery && error.retry === structured.retry);
  assert.equal(written.length, 2);
  assert.match(written[1], /Fixture: click\(1\): delivery not confirmed.*Observe before retrying/);
});

test('explicit operation signals remain bound to cell cancellation and its cleanup barrier', async () => {
  const f = cellFixture(); const app = await f.cua.getApp('Fixture');
  const explicit = new AbortController();
  const barriers = [];
  f.signal.waitUntil = (promise) => { barriers.push(promise); return promise; };
  await app.waitFor({ text: 'Saved' }, { signal: explicit.signal });
  const effective = f.calls.at(-1).opts.signal;
  assert.notEqual(effective, explicit.signal);
  assert.equal(effective.aborted, false);
  f.controller.abort();
  assert.equal(effective.aborted, true);
  assert(barriers.length >= 2); // Native terminal and facade delivery bookkeeping.
});

test('ergonomic aliases: disableDiffing/full, tuple points, variadic hotkey, positional scroll, and docs', async () => {
  const f = fixture();
  const app = await f.cua.getApp('Fixture', { disableDiffing: true });
  assert.deepEqual(f.calls.at(-1), ['get_app', { app: 'Fixture', deliver: true, force_full: true }]);
  await app.getAXState({ disableDiffing: true });
  assert.deepEqual(f.calls.at(-1), ['get_ax_state', { app: 'org.fixture', force_full: true, deliver: true }]);
  await app.getAXStateAndScreenshot({ full: true });
  assert.deepEqual(f.calls.at(-1), ['get_ax_state_and_screenshot', { app: 'org.fixture', force_full: true, deliver: true }]);
  await app.click([120, 240]);
  assert.deepEqual(f.calls.at(-1), ['click', { app: 'org.fixture', x: 120, y: 240 }]);
  await app.click(120, 240);
  assert.deepEqual(f.calls.at(-1), ['click', { app: 'org.fixture', x: 120, y: 240 }]);
  await app.doubleClick(12, 34);
  assert.deepEqual(f.calls.at(-1), ['double_click', { app: 'org.fixture', x: 12, y: 34 }]);
  await app.rightClick(56, 78);
  assert.deepEqual(f.calls.at(-1), ['right_click', { app: 'org.fixture', x: 56, y: 78 }]);
  await app.scroll([10, 20], 'd', 5);
  assert.deepEqual(f.calls.at(-1), ['scroll', { app: 'org.fixture', direction: 'down', amount: 5, x: 10, y: 20 }]);
  await app.hotkey('CMD', 'A');
  assert.deepEqual(f.calls.at(-1), ['hotkey', { app: 'org.fixture', keys: ['CMD', 'A'] }]);
  await app.hotkey('CMD+S');
  assert.deepEqual(f.calls.at(-1), ['hotkey', { app: 'org.fixture', keys: ['CMD', 'S'] }]);
  await f.cua.desktop.click([30, 40]);
  assert.deepEqual(f.calls.at(-1), ['click', { x: 30, y: 40, scope: 'desktop' }]);
  await f.cua.desktop.click(30, 40);
  assert.deepEqual(f.calls.at(-1), ['click', { x: 30, y: 40, scope: 'desktop' }]);
  await f.cua.desktop.doubleClick(31, 41);
  assert.deepEqual(f.calls.at(-1), ['double_click', { x: 31, y: 41, scope: 'desktop' }]);
  await f.cua.desktop.rightClick(32, 42);
  assert.deepEqual(f.calls.at(-1), ['right_click', { x: 32, y: 42, scope: 'desktop' }]);
  await f.cua.desktop.hotkey('CMD', 'SHIFT', 'G');
  assert.deepEqual(f.calls.at(-1), ['hotkey', { keys: ['CMD', 'SHIFT', 'G'], scope: 'desktop' }]);
  const doc = documentation('darwin');
  assert.match(doc, /disableDiffing/);
  assert.match(doc, /forceFull/);
  assert.doesNotMatch(doc, /maxElements/);
  assert.doesNotMatch(doc, /maxDepth/);
  const winDoc = documentation('win32');
  assert.match(winDoc, /\["CTRL", "S"\]/);
  assert.match(winDoc, /\["ALT","TAB"\]/);
  assert.match(winDoc, /Notepad/);
  assert.match(winDoc, /String\.raw/);
});
