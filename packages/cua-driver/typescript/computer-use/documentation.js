import manifest from './interface.json' with { type: 'json' };

const platformGuidance = {
  darwin: 'macOS: use application names, bundle IDs or absolute application paths.',
  win32:
    'Windows: use an exact application name or executable path. Use "CTRL" for standard shortcuts (e.g. ["CTRL", "S"], ["CTRL", "C"]); "CMD" maps to the Windows key. Input delivery is managed by the driver.',
  linux:
    'Linux: only X11 applications are supported. Use "CTRL" for standard shortcuts. The server must inherit DISPLAY, XAUTHORITY and desktop accessibility bus variables.',
};

export function isBrowserDisabled(
  env = typeof process !== 'undefined' ? process.env : undefined,
) {
  const value = env?.QWEN_CUA_DISABLE_BROWSER?.trim().toLowerCase();
  return value === '1' || value === 'true' || value === 'yes';
}

export function documentation(
  platform = process.platform,
  { browserEnabled = !isBrowserDisabled() } = {},
) {
  const isMac = platform === 'darwin';
  const isWin = platform === 'win32';
  const modKey = isMac ? 'CMD' : 'CTRL';
  const switchChord = isMac ? '["CMD","TAB"]' : '["ALT","TAB"]';
  const exampleApp = isMac ? 'TextEdit' : isWin ? 'Notepad' : 'Text Editor';
  const exampleSurface = isMac ? 'sheet' : 'dialog';
  const exampleEnter = isMac ? 'Return' : 'Enter';
  const spillReadHint = isWin
    ? '`(await import("node:fs")).readFileSync(String.raw`<path>`, "utf8")`'
    : '`(await import("node:fs")).readFileSync(path, "utf8")`';

  return [
    '## Computer Use JavaScript runtime',
    'Global `cua` is already loaded. Reuse handles and bindings across calls; top-level const/let/var bindings persist across cells and may be redeclared.',
    'Use `await` for every operation. Calls finish with a terminal result; `timeout_ms` belongs to the `js` tool request (defaults to 120000, max 600000), not app method options. A timeout cancels the cell; actions dispatched before it may have taken effect, so observe before retrying. `js_reset` discards the session.',
    'After context compaction, call `cua.rewriteDocumentation()` before continuing.',
    platformGuidance[platform] ?? 'This platform has no native Computer Use backend.',
    '',
    '## API',
    '```typescript',
    'type Point = number | { x: number; y: number } | [x: number, y: number];',
    'type ObservationOptions = { emit?: boolean };',
    'type StateOptions = ObservationOptions & { forceFull?: boolean; disableDiffing?: boolean };',
    'type StateAndScreenshot = { state: string; screenshot?: Uint8Array };',
    'type WaitMatch = { text: string } | { element: { role?: string; name?: string } };',
    'type WaitCondition = WaitMatch | { gone: WaitMatch } | { window: "opened" | "closed" } | { surface: "menu" | "sheet" | "dialog" | "alert" };',
    'type ActionOptions = { waitFor?: WaitCondition; waitTimeoutMs?: number };',
    'type Direction = "up" | "down" | "left" | "right";',
    '',
    'interface App {',
    '  readonly name: string;',
    '  getAXState(options?: StateOptions): Promise<string>;',
    '  getScreenshot(options?: ObservationOptions): Promise<Uint8Array>;',
    '  getAXStateAndScreenshot(options?: StateOptions): Promise<StateAndScreenshot>;',
    '  waitFor(condition: WaitCondition, options?: { timeoutMs?: number }): Promise<{ met: boolean; elapsedMs: number }>;',
    '  click(target: Point, options?: ActionOptions & { key?: string | string[]; button?: "left" | "right" | "middle"; count?: number }): Promise<void>;',
    '  doubleClick(target: Point, options?: ActionOptions): Promise<void>;',
    '  rightClick(target: Point, options?: ActionOptions): Promise<void>;',
    '  scroll(target: Point, options: ActionOptions & { direction: Direction; amount?: number }): Promise<void>; // amount: 1–50 wheel lines (default 3), not pixels',
    '  drag(options: ActionOptions & { fromX: number; fromY: number; toX: number; toY: number }): Promise<void>;',
    '  setValue(element: number, value: string, options?: ActionOptions): Promise<void>;',
    '  performSecondaryAction(element: number, action: string, options?: ActionOptions): Promise<void>;',
    '  typeText(text: string, options?: ActionOptions): Promise<void>; // types at focused caret',
    '  paste(text: string, options?: ActionOptions): Promise<void>;',
    '  selectText(element: number, text: string, options?: ActionOptions): Promise<void>;',
    '  pressKey(key: string, options?: ActionOptions & { modifiers?: string[] }): Promise<void>;',
    `  hotkey(keys: string[], options?: ActionOptions): Promise<void>; // e.g. ["${modKey}", "S"]`,
    '}',
    '',
    'interface Desktop {',
    '  getScreenshot(options?: ObservationOptions): Promise<Uint8Array>;',
    '  click(point: { x: number; y: number } | [number, number], options?: { key?: string | string[]; button?: "left" | "right" | "middle"; count?: number }): Promise<void>;',
    '  doubleClick(point: { x: number; y: number } | [number, number]): Promise<void>;',
    '  rightClick(point: { x: number; y: number } | [number, number]): Promise<void>;',
    '  scroll(point: { x: number; y: number } | [number, number], options: { direction: Direction; amount?: number }): Promise<void>;',
    '  drag(options: { fromX: number; fromY: number; toX: number; toY: number }): Promise<void>;',
    '  typeText(text: string): Promise<void>;',
    '  pressKey(key: string, options?: { modifiers?: string[] }): Promise<void>;',
    '  hotkey(keys: string[]): Promise<void>;',
    '  keyDown(key: string): Promise<void>;',
    '  keyUp(key: string): Promise<void>;',
    '}',
    '',
    'declare const cua: {',
    '  getState(options?: ObservationOptions): Promise<string>;',
    '  getApp(selector: string, options?: StateOptions): Promise<App>;',
    '  rewriteDocumentation(): string;',
    '  readonly desktop: Desktop;',
    ...(browserEnabled
      ? [
          '  getBrowser(selector?: string | { id: string }): Promise<Browser>;',
          '  getTab(reference: string | { url: string }, options?: { browser?: string | { id: string } }): Promise<BrowserTab>;',
          '  createBrowserTab(browser?: string | { id: string }, url?: string): Promise<BrowserTab>;',
        ]
      : []),
    '};',
    '```',
    '',
    '## Workflow',
    '- Bind each app once: `var app = await cua.getApp("Application");` — the first call automatically displays its full AX state without a screenshot. Reuse that handle variable in later cells. `await cua.getState()` displays application and window inventory.',
    `- After performing UI actions, call \`await app.getAXState()\` (AX-only, no screenshot) to observe the updated UI. For token efficiency it automatically returns a compact diff of what changed. Prefer this default diff output; pass \`{ disableDiffing: true }\` (or \`{ forceFull: true }\`) only when you need a fresh full accessibility tree (for example, after a screenshot-only observation or when earlier element IDs scrolled out of context). If a very large tree is truncated inline, the footer gives the local file path to the full AX snapshot for on-demand reading with ${spillReadHint}.`,
    '- Prefer short numeric element IDs from the latest observation over coordinates whenever an accessibility element is available. Use `app.getScreenshot()` or `app.getAXStateAndScreenshot()` only when you need visual context or pixel coordinates because AX is insufficient. Coordinates `{x,y}` are pixels of this window\'s latest screenshot; take a new screenshot after a window resize, window switch, or display-scale change.',
    '- `app.getAXState()`, `app.getScreenshot()`, and `app.getAXStateAndScreenshot()` automatically wait for the UI to settle after actions — do not add `setTimeout` sleeps before observing. Batch deterministic actions and the final `await app.getAXState()` into one call. Break long loops into short batches and check progress between calls.',
    '- For long async transitions (dialog opening, export finishing, text appearing), attach `waitFor` to an action — `await app.click(12, { waitFor: { text: "Saved" } })` — or call `await app.waitFor(...)`.',
    '- If a standalone `getAXState()` reports no change, do not repeat it without an intervening action; use `{ disableDiffing: true }`, `getScreenshot()`, or `getAXStateAndScreenshot()` only when you need missing context.',
    '- Actions return `undefined` when they succeed. If delivery could not be confirmed, one advisory line lists those actions before the next displayed observation or at the end of the call. Errors carry `code`, `delivery` and `retry`; retry only when `retry === "safe"`. Do not parse message text.',
    '- Persist until the request is fully completed end-to-end. Attempting an action is not completion: verify that the returned UI state visibly shows the requested result. If an action leaves the state unchanged, try another approach. Respond only after the requested state is visibly present, or explain a concrete blocker.',
    '',
    browserEnabled ? '## Desktop & Browser' : '## Desktop',
    `- For an explicit foreground desktop task, call \`await cua.desktop.getScreenshot()\` first, then use \`cua.desktop.click({x,y})\`, \`doubleClick\`, \`rightClick\`, \`scroll\`, \`drag\`, \`typeText\`, \`pressKey\`, or \`hotkey(${switchChord})\`. Do NOT call \`pressKey\` while holding a key via \`keyDown\`; to hold a modifier during a click use \`try { await cua.desktop.keyDown("shift"); await cua.desktop.click({x,y}); } finally { await cua.desktop.keyUp("shift"); }\`.`,
    ...(browserEnabled
      ? [
          '- Browser: `var browser = await cua.getBrowser("Chrome")` displays its documentation and tabs; `var tab = await cua.getTab(tabId, { browser: "Chrome" })` or `cua.getTab({ url }, { browser: "Chrome" })` displays its DOM snapshot; `cua.createBrowserTab("Chrome", url)` opens a tab. Browser tabs keep their browser-use SDK handles (`browser.tabs/user`, `tab.playwright/cua/dom_cua`). Read the selected browser documentation before acting.',
        ]
      : []),
    '',
    '## Output',
    '- Use `js` for GUI interaction and in-memory processing. For local commands or workspace searches, prefer dedicated tools when available.',
    '- If a truncation notice includes a saved text path, pass the quoted path directly to `(await import("node:fs")).readFileSync(path, "utf8")` and display only the section you need. These temporary files rotate and are removed on reset or disposal.',
    '- The following APIs display their result automatically — do NOT wrap them in `nodeRepl.write(...)` or `nodeRepl.emitImage(...)` (doing so duplicates output): `cua.getState()`, `cua.getApp(...)`, `cua.rewriteDocumentation()`, `app.getAXState()`, `app.getScreenshot()`, `app.getAXStateAndScreenshot()`, and `cua.desktop.getScreenshot()`. Pass `{ emit: false }` to suppress auto-display when processing the return value in JS. Use `nodeRepl.write(value)` only for your own computed summaries.',
    '- Imports use `await import()`; `nodeRepl.cwd`, `homeDir`, `tmpDir` and `signal` are available.',
    '',
    '## Tool reference',
    ...manifest.tools.map((tool) => `${['getState', 'getApp'].includes(tool.method) || tool.method.startsWith('desktop.') ? 'cua' : 'app'}.${tool.method}: ${tool.description}`),
    '',
    '## Example',
    '```javascript',
    `var app = await cua.getApp("${exampleApp}");`,
    `await app.hotkey(["${modKey}", "S"], { waitFor: { surface: "${exampleSurface}" } });`,
    'await app.getAXState();',
    '// Next cell after seeing [14] TextField "Save As":',
    'await app.setValue(14, "report.txt");',
    `await app.pressKey("${exampleEnter}", { waitFor: { gone: { text: "Save As" } } });`,
    'await app.getAXState();',
    '```',
  ].join('\n');
}
