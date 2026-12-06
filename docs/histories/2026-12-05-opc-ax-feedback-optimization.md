# OPCBench AX Observation, Window Resolution, Write Feedback, and REPL Optimization

Completed four iterative optimization-and-verification rounds (`v1` -> `v2` -> `v3` -> `v4` / `v4b` ablation) on branch `feat/opc-cua-optimization`, verified across both a **30-task proportional stratified cohort on `deepseek-flash`** and a **10-task 4-way controlled comparison (`C62` vs `v3` vs `v4` vs `v4b`) on `gpt-6.1-sol`**. All ownership, permission, observation-token, and fail-closed contracts are preserved. See [design](../design/opc-ax-feedback-optimization.md).

## Summary of Changes (`v4b` Final Tree)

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
   - Added a bounded `5 x 40ms` settling poll after `kAXErrorSuccess` writes before reporting `write_not_applied`.
   - Preferred `CFString` over `CFNumber` on text controls and editable Chromium `<input type="number">` (`AXIncrementor` exposing `AXSelectedTextRange`).
   - Routed `type_app_text` inside `AXWebArea` directly through `CGEvent` Unicode keystrokes (covering ASCII, CJK/Unicode, and editable `AXIncrementor`).
5. **Persistent REPL ergonomics (`cell-transform.ts`, `documentation.js`)**:
   - Allowed top-level `const` / `let` / `function` / `class` redeclaration across persistent cells while preserving `const` immutability on non-redeclaring reassignment, `var`-over-`var` live closure semantics, and rollback on pre-declaration error.
   - Documented explicitly that `image(...)` / `text(...)` host helpers do not exist inside `node_repl`.

## Verification

- **Local unit, contract, and wire smoke tests**:
  - Rust: `platform-macos` (`530 passed, 0 failed`), `cua-driver-core` (`681 passed, 0 failed`).
  - JS/TS: `npm run build`, `npm run typecheck`, `npm test`, `npm run test:contracts`, `npm run smoke:mcp` all passed.
- **30-Task Proportional Stratified OPCBench Cohort (`deepseek-flash`, all 11 company families `c01`–`c11`, 30/30 valid completions, 0 failed)**:
  - **Historical `0.28.0`**: Mean score `57.41` (population `n=97`: `57.61`).
  - **Reference Native Intel `C62`**: Mean score `65.57` (population `n=97`: `67.47`).
  - **Optimized `v3`**: Mean score **`70.98`** (**`+5.40` vs `C62`**, **`+13.56` vs `0.28`**, head-to-head vs `C62` **17W / 4T / 9L**; `6,213` total requests = `207.1`/task, `-52.6%` vs `0.28` full mean `436.8`).
- **10-Task 4-Way Controlled Comparison (`gpt-6.1-sol`, `c01`–`c10`, BYO-MCP `replace` vs Native Intel `C62`)**:
  - **9-task paired vs `C62`** (all 9 tasks with `score_valid: true` on `C62`):
    - `C62`: Score `71.65` | Reqs `1,054` (1.00×) | Input `103.4M` (1.00×) | Uncached `6.72M` | Output `254.8k`
    - `v3`: Score `74.19` (`+2.55`) | Reqs `1,253` (1.19×) | Input `129.5M` (1.25×) | Uncached `10.07M` | Output `295.8k`
    - `v4` (`\t` indent): Score `68.07` (`-3.58`) | Reqs `987` (0.94×) | Input `105.4M` (1.02×) | Uncached `10.07M` | Output `257.8k`
    - **`v4b` (2-space indent + REPL/stale fixes)**: Score **`76.59` (`+4.94`)** | Reqs **`895` (`0.85×`)** | Input **`88.3M` (`0.85×`)** | Uncached `7.58M` | Output **`244.6k` (`0.96×`)**
  - **10-task paired `v4b` vs `v3` vs `v4`**:
    - `v4b` (`75.75`, `977` reqs, `94.8M` in, `7.98M` uncached, `54` MCP errors) strictly Pareto-dominated both `v3` (`72.68`, `1,341` reqs, `140.1M` in, `10.53M` uncached, `106` errors) and `v4` (`67.17`, `1,089` reqs, `115.3M` in, `10.76M` uncached, `72` errors).

## Scope Notes

- PR creation, remote push, and npm package publishing remain deferred pending explicit authorization.
