# AX Observation, Window Resolution, and Write Feedback Optimization

## Background

Desktop automation trace analysis on macOS x86_64 Electron/Web applications identified five concrete runtime bottlenecks that caused frequent truncated `full` AX fallbacks, `off_space_or_ax_unresolved` refusals, and false `write_not_applied` errors:

1. **Web AX line inflation & defeated container pruning**: macOS Web/Electron nodes report `["AXShowMenu", "AXScrollToVisible"]`. Because `tree.rs` marked empty Web `AXGroup ""` layout wrappers actionable and `projection.rs` printed both actions plus `in_web_content=true`, empty Web wrappers were not collapsed and rendered lines grew overly verbose.
2. **12k budget + truncation resetting diff baseline**: Large Web pages frequently hit the 12,000-char default cap, clearing `delivered_revision` and forcing subsequent `getApp()` / `getAXState()` calls back into full-tree mode.
3. **Glued consecutive observations**: `output-adapter.ts` concatenated consecutive `cua.state` and `advisory` text events without a newline separator.
4. **100ms AX timeout in `exact_target.rs`**: `gather_background_facts` set `AXUIElementSetMessagingTimeout(app, 0.1)` (vs `2.0s` in `bindings.rs`) and checked only `AXWindows` (ignoring exact matches in `AXFocusedWindow`/`AXMainWindow`), causing transient `off_space_or_ax_unresolved` refusals on virtualized Electron apps.
5. **Synchronous write readback on async Web inputs**: `set_value.rs` and `type_text.rs` checked `AXValue` immediately after `AXUIElementSetAttributeValue` without a brief settling poll, firing false `write_not_applied` errors when Electron/React inputs committed asynchronously.

## Design

All changes preserve existing ownership, permission, observation-token, and fail-closed contracts:

- `packages/cua-driver/rust/crates/platform-macos/src/ax/projection.rs` & `tree.rs`:
  - Treat `AXShowMenu` and `AXScrollToVisible` as boilerplate actions on `in_web_content` nodes (`is_boilerplate_web_action`).
  - Exclude empty non-descriptive Web layout containers (`AXGroup`, `AXScrollArea`, `AXLayoutArea`, `AXUnknown` with no content/help) from gaining `has_actionable_action` purely via Web boilerplate actions, allowing `project_app_nodes` to collapse them while keeping all named controls, links, inputs, and custom actions addressable.
  - Omit `in_web_content=true` and Web boilerplate actions from `format_app_body` output while keeping `node.in_web_content` intact on `AXNode` and structured JSON payloads.
  - Skip probing `AXFocused` settability for empty unlabeled layout containers when not currently focused.
- `packages/cua-driver/rust/crates/cua-driver-contract/src/computer_use.rs`, `cua-driver-core/src/computer_use.rs`, `packages/cua-driver/typescript/computer-use/interface.json`:
  - Raise default `max_text_chars` from `12000` to `24000`; keep private (`deliver: false`) reads from invalidating `delivered_revision`; surface explicit observation-only notice on `ax_unresolved`.
  - Compact `get_state` JSON serialization and omit anonymous empty-title windows (`app.is_none() && title.is_empty()`).
- `packages/node-repl/src/output-adapter.ts`, `packages/node-repl/src/cell-transform.ts` & `packages/cua-driver/typescript/computer-use/{runtime.js,documentation.js,README.md}`:
  - Insert a `\n` boundary when coalescing adjacent text events where either side is a `cua.state` or `advisory` block.
  - Deduplicate redundant untagged `nodeRepl.write(...)` echoes (>= 120 chars) matching an already-emitted auto-displayed observation or documentation block in the same execution.
  - Allow top-level `const` / `let` / `function` / `class` redeclaration across persistent cells while preserving `var`-over-`var` live closure semantics, `const` immutability on non-redeclaring reassignment, and rollback on pre-declaration error.
  - Forward AX options on `getApp` and clarify runtime guidance.
- `packages/cua-driver/rust/crates/platform-macos/src/ax/exact_target.rs`, `bindings.rs` & `src/tools/click.rs`:
  - Increase bounded `gather_background_facts` AX timeout to `1.0s` (re-applied after `ensure_chromium_ax_enabled`) and ancestry/focused-window reads to `0.5s`; check `AXFocusedWindow` and `AXMainWindow` for an exact `ax_get_window_id == target_window_id` match when `AXWindows` omits the target window.
  - Treat on-screen modal dialogs/sheets (`NSOpenPanel` / `AXSheet`) where `AXMinimized` is explicitly unsupported (`complete && None`) and `is_on_screen == true` as not minimized.
  - Set a `1.0s` AX messaging timeout with `50ms` retry on `copy_action_names_with_status`, and classify `kAXErrorInvalidUIElement (-25202)` directly as `element_stale` (`not_sent`).
- `packages/cua-driver/rust/crates/platform-macos/src/tools/{set_value.rs,type_text.rs}`:
  - Poll up to `5 × 40ms` (200ms max) after `kAXErrorSuccess` writes before returning `write_not_applied`.
  - Prefer `CFString` over `CFNumber` on editable text controls and editable Chromium `<input type="number">` (`AXIncrementor` exposing `AXSelectedTextRange`).
  - Route `type_app_text` inside `AXWebArea` directly to `CGEvent` Unicode keystrokes.
- Two-space AX tree indentation is retained after internal testing showed `\t` indentation regressed comprehension and token efficiency.

## Validation

1. Rust unit tests (`cua-driver-contract`, `cua-driver-core`, `platform-macos`, `cua-driver-sdk`).
2. JS/TS workspace build, typecheck, unit tests, contract checks, and MCP wire smoke.
