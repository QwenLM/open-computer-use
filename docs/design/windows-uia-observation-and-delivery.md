# 0.31.0 Windows UIA Observation, Input Delivery, and Cross-Platform SDK Parity

## Background

Hardening the Windows native driver (`platform-windows`), core computer-use dispatcher (`cua-driver-core`), TypeScript SDK (`@qwen-code/cua-sdk`), and Node REPL (`@qwen-code/node-repl-mcp`) across complex Win32, XAML/WinUI3, and Chromium/Electron desktop windows exposed several platform-specific defects:

1. **UIA tree-walk throughput, projection noise, and stale-element recovery**: Walking large Chromium/Electron accessibility trees performed per-property COM calls and remote `CompareElements` checks without a bounded cache request or cooperative walk budget. Boilerplate layout containers and actions inflated snapshots, while non-standard interactive web nodes lacked contiguous clickable indices and stale cached elements did not attempt bounded refetch.
2. **COM reference-counting hazard (`STATUS_HEAP_CORRUPTION`)**: Borrowed `IUIAutomationElement::from_raw` handles in `uia::scroll::scroll_element` and the `ExpandCollapsePattern` click path returned early via `?` before `std::mem::forget`, double-releasing cached COM pointers when a control lacked the requested pattern.
3. **Multi-process application ambiguity on Windows**: Multi-process desktop applications (such as Chromium/Electron runtimes) can expose top-level windows across multiple PIDs sharing the same executable path. Emitting one running entry per PID caused `resolve_app` to reject both display-name and exact-path selectors with `app_ambiguous`, and large Start-Menu inventories could push running apps past inline truncation bounds.
4. **Input delivery, focus deadlocks, clipboard paste, and capture geometry**:
   - Synthesized clicks could deadlock `FOREGROUND_TRANSACTION` when re-entering on an already-foreground window, and strict `AttachThreadInput` failed on windows rejecting thread attachment.
   - Desktop-scope HID actions and targeted Win32 injections lacked consistent `ActionExecutionRecord` metadata; UTF-16 surrogate pairs in `SendInput` / `WM_CHAR` were not batched atomically; `PasteTool` returned `unsupported_on_platform` on Windows; and `SetValueTool` did not verify asynchronous readback or fall back for editable controls without `ValuePattern`.
   - Window capture lacked process-level `PER_MONITOR_AWARE_V2` DPI awareness, re-created D3D11 devices per WGC capture, and used inconsistent frame-bound cropping across PrintWindow, WGC, BitBlt, and coordinate mapping.
5. **Windows SDK and REPL compatibility**: Runtime documentation used macOS-only modifier/shortcut examples, pointer methods did not accept positional `(x, y)` coordinates, and entry-point checks in `node-repl` and `install-native.mjs` performed case-sensitive path comparisons on `win32`.

## Design

All changes preserve existing native ownership, permission, observation-token, and fail-closed contracts:

### 1. Batched UIA cache walks, projection, and COM memory safety (`platform-windows`)
- **`uia/mod.rs` & `uia/projection.rs`**:
  - Switched UIA instantiation to `CUIAutomation8` / `IUIAutomation2` with bounded provider timeouts, a 5-second cooperative `ObservationWalkBudget` (8-second outer deadline), and cached `GetFirstChildElementBuildCache` / `GetNextSiblingElementBuildCache` traversal prefetching `RuntimeId`, `HasKeyboardFocus`, `FullDescription`, `AriaRole`, `ExpandCollapseState`, `RangeValue`, and bounding rectangles.
  - Reconciled cached nodes locally via `RuntimeId` instead of remote `CompareElements` COM RPCs.
  - Added `uia/projection.rs` to collapse empty layout wrappers, suppress boilerplate actions, emit `desc`/`id`/`focused`/`expanded`/`disabled` metadata with 2-space indentation, and assign contiguous top-down element indices to surviving interactive and non-Window live nodes (excluding disabled `MenuItem` entries).
- **`uia/cache.rs`, `uia/scroll.rs`, `tools/impl_.rs`**:
  - Wrapped borrowed `IUIAutomationElement::from_raw` handles in `std::mem::ManuallyDrop` across `uia/scroll.rs` and `tools/impl_.rs` so early `?` returns never double-release cached COM references.
  - Added dual-unique `ElementRefetchSignature` stale-element recovery (`get_element_retained_or_refetch`) and mapped `UIA_E_ELEMENTNOTAVAILABLE` directly to `element_stale`.
  - Added UIA `ScrollPattern` support in `ScrollTool`, 80ms repaint settle plus bounded directional wheel reveal in `element_visible_center`, and shared `AX_READINESS_BUDGET` waiting in `GetWindowStateTool` for cold Chromium UIA wake-up.

### 2. Multi-PID app resolution and Windows inventory hygiene (`platform-windows`, `cua-driver-core`)
- **`platform-windows/src/tools/impl_.rs` (`ListAppsTool`)**:
  - Folded multiple running PIDs that resolve to the same executable/installed-app identity onto the primary PID ranked by `(is_foreground, has_titled_visible_window, is_visible_unminimized, max_window_area)`.
- **`cua-driver-core/src/computer_use.rs`**:
  - Filtered background Windows system shell/host daemons in `get_state`, sorted running applications first, and capped non-running Start-Menu entries at 60.
  - Updated `resolve_app` to prefer a unique running entry over non-running shortcut duplicates, fold same-identity multi-PID running entries (preferring `active: true`) while preserving `app_ambiguous` for genuinely distinct applications, and fall back to unique running window-title matching on `app_not_found` / `app_ambiguous`.

### 3. Windows input delivery, clipboard paste, and DPI-consistent capture (`platform-windows`, `cua-driver-core`)
- **`input/mouse.rs`, `input/keyboard.rs`, `tools/impl_.rs`, `cua-driver-core/src/computer_use/action.rs`**:
  - Fixed `FOREGROUND_TRANSACTION` self-deadlock via `send_click_synthesized_already_foreground` and added soft `AttachThreadInput` fallback.
  - Batched UTF-16 surrogate pairs atomically for `SendInput` and `WM_CHAR`; skipped `0xE8` sentinel draining for desktop/window-switching hotkeys (`Alt+Tab`, `Win+*`).
  - Attached `desktop_hid_action_record()` to desktop/foreground HID tools, removed Chromium single left-click `PostMessageW` dispatch, and classified proven `ActionTransport::WindowsTargetedInjection` delivery consistently.
  - Auto-escalated `background_occluded` (`sent: false`) actions in `cua-driver-core` to foreground delivery, and returned pre-send `background_unavailable` (`sent: false`) on occluded `DoubleClickTool` / `RightClickTool`.
  - Implemented native Windows `PasteTool` (`CF_UNICODETEXT` save, set, `Ctrl+V`, and restore with explicit `ActionExecutionRecord`).
  - Added `5 × 40ms` readback polling, `SelectionItemPattern` support, and keyboard fallback for `Edit`/`Document` controls lacking `ValuePattern` in `SetValueTool`, plus direct-launch fallback in `LaunchAppTool` when standard-user de-elevation tokens are unavailable.
- **`lib.rs`, `capture.rs`, `wgc.rs`, `win32/windows.rs`**:
  - Enabled `SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2)` at driver initialization, filtered `DWMWA_CLOAKED` windows, cached a singleton D3D11 device in `wgc.rs`, and unified `DWMWA_EXTENDED_FRAME_BOUNDS` + 1px border cropping across PrintWindow, WGC, BitBlt, and `bitmap_to_screen`.

### 4. SDK ergonomics and Windows path compatibility (`@qwen-code/cua-sdk`, `@qwen-code/node-repl-mcp`)
- **`packages/cua-driver/typescript/computer-use/{runtime.js,runtime.d.ts,documentation.js}`**:
  - Added positional `(x, y, options?)` support on `app` and `desktop` `click`, `doubleClick`, and `rightClick` methods with matching TypeScript declarations and unit tests.
  - Made runtime documentation platform-aware for `win32`, `linux`, and `darwin` (`CTRL` vs `CMD`, `ALT+TAB`, `Notepad`, `dialog`, `Enter`, and `String.raw` path reading on Windows).
- **`packages/node-repl/src/index.ts` & `packages/cua-driver/typescript/scripts/install-native.mjs`**:
  - Switched entry-point checks to `realpathSync.native` with case-insensitive path comparison on `win32`.

## Validation

1. Local workspace & native checks: `corepack pnpm install --frozen-lockfile --ignore-scripts`, `npm run build`, `npm run typecheck`, `npm test`, `npm run test:contracts`, `npm run smoke:mcp`, `npm run check:native`, `cua-contract-gen all --check`, Rust unit tests (`cua-driver-contract`, `cua-driver-core`, `cua-driver-sdk`), and Windows cross-compilation checks (`cargo xwin check --tests -p platform-windows --target x86_64-pc-windows-msvc` and release `cua-driver-sdk` DLL build).
2. See [release history](../histories/2026-12-11-release-0.31.0-preparation.md) for the aligned `0.31.0` preparation checklist and validation record.
