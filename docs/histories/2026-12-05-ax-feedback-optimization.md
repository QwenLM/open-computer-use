# AX Observation, Window Resolution, Write Feedback, and REPL Optimization

Completed iterative optimization and verification of macOS AX observation, modal readiness, Web/Chromium form input reliability, and Node REPL ergonomics. All ownership, permission, observation-token, and fail-closed contracts are preserved. See [design](../design/ax-feedback-optimization.md).

## Summary of Changes

1. **AX Web projection & container pruning (`projection.rs`, `tree.rs`)**:
   - Suppressed boilerplate Web actions (`AXShowMenu`, `AXScrollToVisible`) and per-line `in_web_content=true` text from `format_app_body` while preserving `node.in_web_content` on `AXNode` and structured JSON, and preserving `[id] Role "title"` syntax and 2-space indentation.
   - Stopped promoting empty unlabeled layout containers (`AXGroup`, `AXScrollArea`, `AXLayoutArea`, `AXUnknown`) to addressable nodes via Web boilerplate actions or `AXFocused` settability unless currently focused.
2. **Observation budget, diff continuity & output formatting (`cua-driver-contract`, `cua-driver-core`, `output-adapter.ts`, `documentation.js`)**:
   - Raised default `max_text_chars` from `12000` to `24000`, preserved `delivered_revision` across hidden (`deliver: false`) reads, compacted `get_state` JSON by filtering anonymous empty-title windows, inserted newline boundaries between coalesced structured text events, and deduplicated redundant untagged `nodeRepl.write(...)` echoes (>= 120 chars).
3. **Exact-target window, dialog & stale-element resolution (`exact_target.rs`, `bindings.rs`, `click.rs`)**:
   - Raised `gather_background_facts` AX timeout to `1.0s` (re-applied after `ensure_chromium_ax_enabled`) and ancestry/focused-window timeout to `0.5s`; checked `AXFocusedWindow`/`AXMainWindow` for exact `target_window_id` match when omitted from `AXWindows`.
   - Treated on-screen dialogs/sheets (`NSOpenPanel` / `AXSheet`) where `AXMinimized` is explicitly unsupported (`complete && None`) and `is_on_screen == true` as not minimized.
   - Added `1.0s` timeout + `50ms` retry on `copy_action_names_with_status` in `click.rs`, and classified `kAXErrorInvalidUIElement (-25202)` directly as `element_stale` (`not_sent`).
4. **Web/Electron text & numeric input reliability (`set_value.rs`, `type_text.rs`)**:
   - Added a bounded `5 × 40ms` settling poll after `kAXErrorSuccess` writes before reporting `write_not_applied`.
   - Preferred `CFString` over `CFNumber` on text controls and editable Chromium `<input type="number">` (`AXIncrementor` exposing `AXSelectedTextRange`).
   - Routed `type_app_text` inside `AXWebArea` directly through `CGEvent` Unicode keystrokes (covering ASCII, CJK/Unicode, and editable `AXIncrementor`).
5. **Persistent REPL ergonomics (`cell-transform.ts`, `documentation.js`)**:
   - Allowed top-level `const` / `let` / `function` / `class` redeclaration across persistent cells while preserving `const` immutability on non-redeclaring reassignment, `var`-over-`var` live closure semantics, and rollback on pre-declaration error.
   - Clarified in runtime documentation that observation methods auto-display without separate host helper wrappers.

## Verification

- Rust unit tests: `platform-macos` (`530 passed, 0 failed`), `cua-driver-core` (`681 passed, 0 failed`), `cua-driver-contract` (`39 passed, 0 failed`).
- JS/TS workspace: `npm run build`, `npm run typecheck`, `npm test`, `npm run test:contracts`, and `npm run smoke:mcp` all passed.
- Verified end-to-end on macOS desktop GUI workflows with reduced errors, fewer full-tree fallbacks, and lower token overhead.
