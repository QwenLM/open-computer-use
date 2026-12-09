# 0.30.0 Driver Reliability, Observation Performance, and SDK Ergonomics

## Background

Full-suite 100-task OPCBench macOS evaluations of `0.29.0` across three model families (`gpt-6.1-sol`, `deepseek-v4.1-flash-1017`, and `qwen4-air`) against Native Intel `C62` uncovered four systemic bottlenecks spanning the macOS native driver, core observation loop, TypeScript SDK runtime, and Node REPL kernel:

1. **Incomplete macOS AX walks on dense Electron/Web windows**: Per-attribute `AXUIElementCopyAttributeValue` IPC calls inside `tree.rs` frequently exhausted the 1-second `ObservationWalkBudget` on large ERP/commerce DOMs, causing repeated `capture_incomplete` observations and breaking diff continuity.
2. **Premature post-action settling and false desktop advisories**: `computer_use.rs` stamped `last_action` *before* dispatching the action (including cursor animation) and never re-polled when the first post-action AX snapshot returned `no_change` or `capture_incomplete`. Transient `lineage.is_none()` cleared `shot`/`bound_once`, cascading into spurious `screenshot_required` errors. Desktop-scope HID actions lacked an `ActionExecutionRecord`, emitting hundreds of false `Sent but not confirmed: Desktop: delivery evidence unavailable` advisories per run.
3. **Diff bloat and missing element-cache recovery**: `observation_revision.rs` emitted full lines for every removed node (and pulled removed-node ancestors into `CONTEXT`), inflating diff size on page transitions; stale cache lookups did not attempt a bounded refetch; and deep React/Electron trees exceeded `MAX_ANCESTRY_DEPTH = 40`.
4. **SDK/documentation ergonomics and duplicate AX writes**: `documentation.js` lacked a typed TypeScript API block and omitted `{ disableDiffing: true }` / `{ forceFull: true }` and return-type contracts, causing models to fall back to repetitive screenshots (`45–50`/task on DeepSeek and `qwen4-air`) and wrap auto-displayed `getAXState()` returns in `nodeRepl.write(...)` (`30–47` duplicate writes/task).

## Design

All changes preserve existing native ownership, permission, observation-token, and fail-closed contracts:

### 1. Batched macOS AX reads, walk budget, and target resolution (`platform-macos`)
- **`ax/bindings.rs` & `ax/tree.rs`**:
  - Added FFI binding and decoder for `AXUIElementCopyMultipleAttributeValues` (`copy_walk_attributes`), fetching 16 scalar/geometry attributes (`AXRole`, `AXTitle`, `AXValue`, `AXPlaceholderValue`, `AXDescription`, `AXIdentifier`, `AXHelp`, `AXEnabled`, `AXFocused`, `AXPosition`, `AXSize`, `AXValueDescription`, `AXMinValue`, `AXMaxValue`, `AXSelected`, `AXSubrole`) in a single Mach IPC round-trip with per-attribute fallback.
  - Skipped `AXTitleUIElement` reads on roles that cannot carry it, extracted `WebArea` URLs, and raised `ObservationWalkBudget` from `1s` to `5s`.
  - Updated `promote_projected_app_nodes` to retain disabled buttons and static text contiguously.
- **`ax/exact_target.rs`, `ax/cache.rs`, `ax/projection.rs`, `tools/*.rs`**:
  - Raised `MAX_ANCESTRY_DEPTH` from `40` to `128`, recorded ancestor `AXWebArea` window-ID fallback candidates, and tracked `attached_to_window_id` on proven modal `AXSheet` records.
  - Added `get_element_retained_or_refetch` for element-cache lookup across action tools (`click`, `double_click`, `right_click`, `scroll`, `select_text`, `set_value`, `perform_secondary_action`).
  - Added `desktop_hid_action_record()` (`ActionTransport::MacosCgEventHid`, `ActualDelivery::Foreground`, `ActionEffect::Unverifiable`) and attached it to desktop-scope returns in `click.rs`, `drag.rs`, `hotkey.rs`, `press_key.rs`, `scroll.rs`, and `type_text.rs`.

### 2. Core settling, compact diffs, and spillover (`cua-driver-core`, `cua-driver-contract`)
- **`cua-driver-core/src/computer_use.rs` & `action.rs`**:
  - Recorded `state.last_action = Some(Instant::now())` *after* `self.act(...)` completes.
  - When a post-action `get_window_state` first returns `no_change` or `capture_complete == false`, re-poll up to 3 times (`150ms`, `250ms`, `350ms`) against the same pre-action baseline.
  - Preserved `shot` and `bound_once` when `lineage` is transiently `None`, and cleared `delivered_revision` on `element_outside_target_window` (alongside `element_stale`) for one-shot full resync.
  - Spilled full AX snapshots to a local temp file with a footer path when inline AX text is truncated, and classified `ActionTransport::MacosCgEventPid` with proven `Background | Foreground` delivery as `delivered_unverified` without false uncertainty advisories.
- **`cua-driver-core/src/observation_revision.rs`**:
  - Replaced line-by-line `REMOVED` node dumps with compact `REMOVED: [a-b, c]` ID range summaries and stopped inserting removed-node ancestors into `CONTEXT`.

### 3. SDK ergonomics, typed documentation, and REPL deduplication (`@qwen-code/cua-sdk`, `@qwen-code/node-repl-mcp`)
- **`packages/cua-driver/typescript/computer-use/{runtime.js,runtime.d.ts}`**:
  - Added zero-side-effect parameter compatibility: `disableDiffing` / `full` aliases mapping to `force_full`, `[x, y]` coordinate tuples on app and desktop pointer methods, variadic `hotkey('CMD', 'A')` and `'CMD+A'` chords, and positional `scroll(target, direction, amount)` with `u`/`d`/`l`/`r` shorthands.
- **`packages/cua-driver/typescript/computer-use/documentation.js`**:
  - Replaced prose-only runtime guidance with a concise TypeScript `## API` block (explicit `Promise<string>`, `Promise<Uint8Array>`, `{ state, screenshot? }`, `ObservationOptions`, `StateOptions`, `ActionOptions`), `## Workflow`, `## Desktop & Browser`, `## Output`, `## Tool reference`, and `## Example` without exposing low-level truncation knobs (`maxElements`/`maxDepth`).
- **`packages/node-repl/src/runtime/kernel.mjs`**:
  - Tracked exact `cua.state`-tagged text payloads emitted during the active cell (`emittedCuaTexts`) and skipped identical untagged `write`/`console` echoes in that same cell, while keeping sliced/filtered outputs and cross-cell writes untouched.

## Validation

1. Local workspace & native checks: `corepack pnpm install --frozen-lockfile --ignore-scripts`, `npm run build`, `npm run typecheck`, `npm test`, `npm run test:contracts`, `npm run smoke:mcp`, `npm run check:native`, `cua-contract-gen all --check`, and Rust unit test suites (`cua-driver-contract`, `cua-driver-core`, `cua-driver-sdk`, `platform-macos`).
2. Multi-model 100-task OPCBench macOS evaluations comparing `0.30.0` (`R2`) against `v9c` and Native Intel `C62` across `gpt-6.1-sol`, `deepseek-v4.1-flash-1017`, and `qwen4-air`; see [release history](../histories/2026-12-09-release-0.30.0-preparation.md).
