# OPCBench AX Observation, Window Resolution, and Write Feedback Optimization

## Background

Cross-benchmark trajectory analysis comparing `qwencu 0.28.0` against Native Intel `C62` on OPCBench x86 macOS (6 paired full streams + 89-task verifier rule alignment) identified five concrete runtime bottlenecks that caused 87% of AX reads to fall back to truncated `full` trees, 84.9% of truncations to occur on `getApp()` calls, 151 `off_space_or_ax_unresolved` refusals, and 64 `write_not_applied` errors (with 14/14 checkable post-reads already showing the target value):

1. **Web AX line inflation & defeated container pruning**: Every macOS Web/Electron node reports `["AXShowMenu", "AXScrollToVisible"]`. Because `tree.rs` marked empty Web `AXGroup ""` layout wrappers actionable and `projection.rs` printed both actions plus `in_web_content=true` (+59 chars/line), empty Web wrappers were never collapsed (23.5% of rows), indentation averaged 23.4 spaces/line, and lines averaged 104 chars (3.24× C62's 32.1 chars/line).
2. **12k budget + truncation resetting diff baseline**: Any Web page over ~114 nodes hit the 12,000-char default cap, which cleared `delivered_revision` and forced subsequent `getApp()` / `getAXState()` calls back into full-tree mode.
3. **Glued consecutive observations**: `output-adapter.ts` concatenated consecutive `cua.state` and `advisory` text events without a newline separator.
4. **100ms AX timeout in `exact_target.rs`**: `gather_background_facts` set `AXUIElementSetMessagingTimeout(app, 0.1)` (vs `2.0s` in `bindings.rs`) and checked only `AXWindows` (ignoring exact matches in `AXFocusedWindow`/`AXMainWindow`), causing transient `off_space_or_ax_unresolved` refusals on virtualized Electron apps.
5. **Synchronous write readback on async Web inputs**: `set_value.rs` and `type_text.rs` checked `AXValue` immediately after `AXUIElementSetAttributeValue` without a brief settling poll, firing false `write_not_applied` errors when Electron/React inputs committed asynchronously.

## Design

All changes preserve existing ownership, permission, observation-token, and fail-closed contracts:

- `packages/cua-driver/rust/crates/platform-macos/src/ax/projection.rs` & `tree.rs`:
  - Treat `AXShowMenu` and `AXScrollToVisible` as boilerplate actions on `in_web_content` nodes (`is_boilerplate_web_action`).
  - Exclude empty non-descriptive Web layout containers (`AXGroup`, `AXScrollArea`, `AXLayoutArea`, `AXUnknown` with no content/help) from gaining `has_actionable_action` purely via Web boilerplate actions, allowing `project_app_nodes` to collapse them while keeping all named controls, links, inputs, and custom actions addressable.
  - Omit `in_web_content=true` and Web boilerplate actions from `format_app_body` output while keeping `node.in_web_content` intact on `AXNode` and structured JSON payloads.
- `packages/cua-driver/rust/crates/cua-driver-contract/src/computer_use.rs`, `cua-driver-core/src/computer_use.rs`, `packages/cua-driver/typescript/computer-use/interface.json`:
  - Raise default `max_text_chars` from `12000` to `24000`; keep private (`deliver: false`) reads from invalidating `delivered_revision`; surface explicit observation-only notice on `ax_unresolved`.
- `packages/node-repl/src/output-adapter.ts` & `packages/cua-driver/typescript/computer-use/{runtime.js,documentation.js,README.md}`:
  - Insert a `\n` boundary when coalescing adjacent text events where either side is a `cua.state` or `advisory` block, keeping plain `nodeRepl.write` streaming and single-observation text unchanged.
  - Forward AX options on `getApp` and document `cua.getApp(selector, { emit: false })` and handle reuse.
- `packages/cua-driver/rust/crates/platform-macos/src/ax/exact_target.rs` & `bindings.rs`:
  - Increase bounded `gather_background_facts` AX timeout to `1.0s` (re-applied after `ensure_chromium_ax_enabled`) and ancestry/focused-window reads to `0.5s`.
  - Check `AXFocusedWindow` and `AXMainWindow` for an exact `ax_get_window_id == target_window_id` match when `AXWindows` omits the target window; never accept sibling windows.
- `packages/cua-driver/rust/crates/platform-macos/src/tools/{set_value.rs,type_text.rs}`:
  - When `AXValue` / `AXSelectedText` write returns `kAXErrorSuccess` but immediate readback does not match, poll up to `5 × 40ms` (200ms max) before returning `write_not_applied`.

### Round 2 & Round 3 Follow-Up Refinements

Post-Round-1 and Post-Round-2 trajectory audits uncovered additional high-frequency failure modes in virtualized macOS Web/Electron apps and modal dialogs:

- `packages/cua-driver/rust/crates/platform-macos/src/ax/exact_target.rs`:
  - Treat on-screen modal dialogs/sheets (such as `NSOpenPanel` / `AXSheet`) where `AXMinimized` is explicitly unsupported (`complete && None`) and `window_info_by_id(window_id).is_on_screen == true` as not minimized, eliminating false `minimized_or_hidden_window` refusals while preserving fail-closed behavior on genuine minimized or timed-out reads.
- `packages/cua-driver/rust/crates/platform-macos/src/tools/click.rs`:
  - Set a `1.0s` AX messaging timeout before `copy_action_names_with_status` and retry once after `50ms` if the read is incomplete.
- `packages/cua-driver/rust/crates/cua-driver-core/src/computer_use.rs`:
  - Compact `get_state` JSON serialization and omit anonymous empty-title windows (`app.is_none() && title.is_empty()`), preventing Turn-1 `getState()` output from exceeding the model token budget and truncating initial runtime documentation.
- `packages/cua-driver/rust/crates/platform-macos/src/tools/set_value.rs`:
  - Prefer `CFString` over `CFNumber` on text controls (`AXTextField`, `AXTextArea`, `AXSearchField`, `AXComboBox`) and editable Chromium `<input type="number">` (`AXIncrementor` exposing `AXSelectedTextRange`). Previously, numeric strings (e.g., `"5631.90"`, `"119"`, order IDs) sent a `CFNumber` that Chromium acknowledged with `kAXErrorSuccess` without mutating the DOM.
- `packages/cua-driver/rust/crates/platform-macos/src/tools/type_text.rs`:
  - Route `type_app_text` inside `AXWebArea` directly to `CGEvent` Unicode keystrokes (`type_text_with_delay`, covering ASCII, CJK/Unicode, and editable `AXIncrementor`) instead of relying on `AXSelectedText` writes that React/Vue inputs frequently ignore or revert.
- `packages/cua-driver/rust/crates/platform-macos/src/ax/tree.rs`:
  - Skip probing `AXFocused` settability for empty unlabeled layout containers (`AXGroup`, `AXScrollArea`, `AXLayoutArea`, `AXUnknown`) when not currently focused, allowing `project_app_nodes` to collapse deep wrapper chains and reduce leading-whitespace bloat.
- `packages/node-repl/src/output-adapter.ts`:
  - Deduplicate redundant untagged `nodeRepl.write(...)` echoes (>= 120 chars) that match an already-emitted auto-displayed observation or documentation block in the same execution, preventing 10k-token budget overflow from falsely dropping `cua.state` revision tags and breaking diff mode.

### Round 4 (`v4b`) REPL Ergonomics & Stale-Element Refinements

Empirical error census across 19 completed OPCBench trajectories (`3,421` MCP calls, `319` errors) showed two remaining high-frequency friction categories accounting for >50% of all remaining errors:

- `packages/node-repl/src/cell-transform.ts` & `packages/cua-driver/typescript/computer-use/documentation.js`:
  - Allow top-level `const` / `let` / `function` / `class` redeclaration across persistent cells while preserving `var`-over-`var` live closure semantics, `const` immutability on non-redeclaring reassignment, and error rollback before redeclaration executes.
  - Explicitly note that host `image(...)` / `text(...)` helpers do not exist inside `node_repl` (`getScreenshot()` and `getAXState()` auto-display), eliminating `ReferenceError: image is not defined` loops.
- `packages/cua-driver/rust/crates/platform-macos/src/ax/bindings.rs` & `src/tools/click.rs`:
  - Track `kAXErrorInvalidUIElement (-25202)` on `CopiedAXActions.stale` and return structured `element_stale` (`not_sent`) instead of `operation_failed` (`delivery: unknown`) when a prior live-filtering mutation unmounts the target DOM element.
- **Indentation ablation (`v4` vs `v4b`)**: Switching tree indentation from 2 spaces to `\t` (`v4`) degraded `gpt-6.1-sol` 10-task score by `-8.58` points and raised uncached input tokens by `+34.8%` compared to keeping 2-space indentation (`v4b`), which preserved LLM tree-depth comprehension and prompt-cache efficiency while achieving the lowest request and token counts across all arms. Therefore 2-space indentation is retained.

## Validation Plan

1. Rust unit tests (`cua-driver-contract`, `cua-driver-core`, `platform-macos`, `cua-driver-sdk`), JS/TS workspace build, typecheck, unit tests, contract checks, and MCP wire smoke.
2. Offline x86_64 macOS BYO-MCP bundle (`wanli.mcp-bundle.v1`) local stdio handshake + probe test.
3. Live AP OPCBench (`sh-prod-1`, `docker-osx-263-codex`, `deepseek-flash`): 1-task `replace` smoke (`c09_05`) verifying exact dylib SHA-256 and desktop probe, followed by 5-task controlled comparison (`c09_05`, `c06_05`, `c05_02`, `c04_04`, `c07_04`).
