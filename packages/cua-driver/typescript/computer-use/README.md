# Computer Use runtime

Register `@qwen-code/node-repl-mcp` as an MCP server. Its `js` tool preloads the global `cua` object and displays the current platform's documentation. Use `cua.rewriteDocumentation()` after context compaction.

```js
var app = await cua.getApp('TextEdit'); // full AX text, no image
await app.click(3);
await app.typeText('Hello');
await app.getAXState(); // driver-rendered diff
```

`getAXState` returns AX text, `getScreenshot` returns `Uint8Array`, and `getAXStateAndScreenshot` returns `{state, screenshot?}`. They display their output automatically. `{emit:false}` suppresses display and does not advance the displayed AX baseline. A hidden AX read returns the current tree rather than a diff, still subject to capture and text limits. `getApp` also accepts `emit:false`; it returns an app handle, not the initial text. Later displayed observations normally show changes. A combined observation still returns AX state if the screenshot is unavailable.

If the driver truncates AX text, try `await app.getAXState({forceFull:true, maxTextChars:48000})` to read the current window again with a larger text budget (default 24000, range 512–1000000). `cua.getApp` and `app.getAXStateAndScreenshot` accept the same AX options. This does not increase the Node REPL's output limit: for large trees, use `emit:false` and write only the lines you need.

Screenshot-only calls skip accessibility walking. Coordinates use the latest screenshot of that window; take a new screenshot after a window resize, window switch, or display-scale change. Actions return void; observe their result in the same JavaScript call. A dispatched action is never automatically replayed.

The native driver owns application/window resolution, short IDs, snapshot cursors, rendering, text budgets, delivery and errors. Each app operation uses one SDK call; cancellation of an action wait additionally notifies the same session to stop only its wait tail. The action still reaches a native terminal result. IDs are scoped to the current app window and authenticated session. Errors preserve `code`, `reason`, `sent`, `delivery`, `retry` and `next` across direct MCP and JavaScript. Unconfirmed dispatches are merged into one advisory before the next displayed observation, before an error, or at cell end. If raw or model output limits truncate the cell, one bounded advisory retains up to five app-labelled examples and the remaining count; it shares the model text budget. Retry only when `retry` is `safe`.

The direct `qwen-cua-driver mcp` entry point exposes the same app operations and parameters, using snake_case names. `computer-use/interface.json` is generated from the Rust contract with `cargo run -p cua-driver-contract --bin cua-contract-gen -- computer-use`; the same source supplies MCP descriptions and runtime documentation. Set the host environment `CUA_DRIVER_EXTRA_TOOLS=1` to also list advanced native tools. The underlying typed SDK remains available from `@qwen-code/cua-sdk` for native integrations.

`ComputerUse.create()` owns an embedded native runtime and its authenticated session. Standalone daemon clients use the low-level `CuaDriver.connect(socketPath)` transport. The compatibility `ComputerUse.connect()` factory cannot bind a trusted facade session to an ordinary `serve` daemon. Close the owning transport when finished. Node REPL supplies cancellation barriers and waits for native cleanup after dispatch.

Linux supports X11 applications, including X11 apps under XWayland. Inherit DISPLAY, XAUTHORITY and the desktop accessibility session bus. Native Wayland targets are unsupported.


## Explicit desktop and browser interfaces

`cua.desktop.getScreenshot()` displays the primary display. Desktop point actions use pixels from that session's latest image; changed display geometry invalidates it. `click({x,y},{key:'shift'})` holds modifiers around one click. `keyDown/keyUp` are session-owned desktop operations; use try/finally and release keys before app input or ordinary text/chords. Normal reset, session end and runtime shutdown release held keys; abrupt process termination cannot promise release.

`cua.getBrowser('Chrome')` displays that browser's documentation and tabs. `getTab(id,{browser:'Chrome'})` or an unambiguous `{url}` displays its DOM snapshot; `createBrowserTab('Chrome',url)` opens and displays a tab. These return the existing browser-use SDK objects without changing their methods or behavior. Browser extension setup remains required. The browser SDK is a same-version npm dependency, separate from the native driver. Set `QWEN_CUA_DISABLE_BROWSER=1` (or pass `{ browserEnabled: false }` to `createCua`) to omit browser APIs from runtime documentation and reject browser calls without loading `@qwen-code/browser-use`.

Direct MCP uses the same operation names with `scope:'desktop'` instead of `app`. The default manifest includes `wait_for`. Internal start/end lifecycle calls remain callable without enlarging the default inventory.

## Waiting and migrating to 0.28

Use `await app.waitFor({text:'Saved'}, {timeoutMs:10000})` to return `{met, elapsedMs}` without displaying. Conditions also include `{element:{role,name}}`, `{gone:{text}}`, `{window:'opened'|'closed'}` and `{surface:'menu'|'sheet'|'dialog'|'alert'}`. Text and element waits require the match count to increase from the initial baseline. A timeout returns `met:false`. Attach `{waitFor:condition, waitTimeoutMs:10000}` to an app action to capture its baseline before dispatch.

Upgrade the native driver, SDK and Node REPL together to 0.28. Screenshot results are now bytes (including desktop screenshots); combined results are objects. Remove `emitImage(await app.getScreenshot())`: images display themselves, and repeated emission within a cell is deduplicated. The cell timeout is now 120000 ms, maximum 600000 ms; cancellation may follow an already-dispatched action, so observe before continuing. Long cells retain the newest text and images; omitted app observations force the next displayed AX state to be full.

Browser handles keep their existing browser-use semantics. App observation and wait options do not change browser methods.
