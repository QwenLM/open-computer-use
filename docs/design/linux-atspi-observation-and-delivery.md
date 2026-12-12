# 0.32.0 Linux AT-SPI Observation, Projection, and X11 Input Delivery

## Background

Hardening the Linux native driver (`platform-linux`) and core computer-use dispatcher (`cua-driver-core`) across GTK, Qt, and Chromium/Electron X11 desktop applications exposed several Linux-specific bottlenecks and correctness gaps:

1. **AT-SPI walk latency, repeated full-tree scans, and `Action.GetActions()` marshaling hazard**:
   - Actuation and post-action state readback (`perform_action`, `set_value`, `focus_element`, `type_into_editable`, `get_element_bounds_in_window`, `read_element_state`) re-walked the entire application tree instead of addressing cached `AtspiIdentity { unique_owner, object_path }` proxies directly.
   - The shared AT-SPI Tokio runtime used a single worker thread with a 1s–2s walk timeout, did not reconnect when the session accessibility bus restarted, fetched node attributes sequentially, and ran full-tree bounding-box queries even on `app_context: true` accessibility-only reads.
   - Calling D-Bus `Action.GetActions()` (`a(sss)`) can trigger a libdbus marshaling abort inside Ubuntu 22.04 `at-spi2-atk` / Chromium bridges; reading `NActions` with concurrent `GetName(i)` calls avoids that crash path.
2. **AT-SPI Hypertext placeholder pollution and blocked layout collapse in `app-tree-v1`**:
   - Chromium/ATK bridges expose `org.a11y.atspi.Text` on non-editable structural containers (`panel`, `section`, `frame`, `landmark`, `table row`, etc.) populated with embedded-object replacement characters (`U+FFFC`) and child text concatenations. Copying those strings into `name` / `value` inflated snapshots and defeated wrapper folding.
   - In `app-tree-v1`, pre-walk `element_index` values and boilerplate/inherited AT-SPI actions (`showContextMenu`, `clickAncestor`, `scrollToPoint`, `scrollToVisible`, `showMenu`, `doDefault`) caused `protected()` in `atspi/projection.rs` to retain every empty `<panel> ""`, `<section> ""`, and redundant child `<static>` node in Chromium/Electron trees.
3. **Stale-element recovery, off-screen element reveal, and structured error mapping**:
   - Cached AT-SPI entries lacked refetch signatures, and element-level errors (`StaleAtspiElement`, `TargetOccluded`, `PopupKeyboardGrab`, `PointOutsideWindow`, off-screen visibility failures) were not consistently mapped to typed `sent: false` error codes in `linux_input_error`.
   - When AT-SPI `Component.ScrollTo` did not bring an off-screen element inside a CSS `overflow: auto` container into view, pointer clicks failed immediately without a bounded directional wheel-scroll reveal or structured `element_not_visible` refusal.
4. **Delivery receipts, clipboard paste, CJK/Unicode typing, and Xlib resource safety**:
   - Desktop and foreground XTest tools omitted `desktop_hid_action_record()`, and `cua-driver-core` did not classify proven `LinuxUinput`, `LinuxPty`, and `LinuxXTest` deliveries, producing false unconfirmed-delivery advisories.
   - `PasteTool` and `SelectTextTool` were missing on Linux; `TypeTextTool` failed whenever a non-ASCII string required more spare X11 keycodes than available or targeted a window without `_NET_WM_PING`; `SetValueTool` lacked readback polling, toggle/radio handling, and keyboard fallback.
   - Multiple Xlib call sites leaked `Display*` handles on early `?` returns, bypassed `XInitThreads()`, or modified the process-global `XSetErrorHandler` without synchronization.
5. **X11 window/app inventory and capture throughput**:
   - `ListWindowsTool` included desktop shell windows (`DESKTOP`, `DOCK`, `SPLASH`, `NOTIFICATION`, `SKIP_TASKBAR`) and omitted `minimized` state; `ListAppsTool` emitted duplicate running entries across multi-PID processes and missed recursive XDG/Flatpak/Snap `.desktop` entries and `StartupWMClass` matching; `cua-driver-core` `get_state` lacked Linux daemon filtering and applied macOS `/usr/`/`/opt/` CLI filtering on Linux.
   - Screen capture created fresh X11/external-process state instead of reusing a persistent `XShmSession` -> `XGetImageSession` fast path.

## Design

All changes preserve existing native ownership, permission, observation-token, focus-guard, and fail-closed contracts:

### 1. Direct AT-SPI addressing, pipelined walks, and Hypertext-safe projection (`platform-linux/src/atspi/`)
- **`atspi/native.rs` & `atspi/mod.rs`**:
  - Expanded the AT-SPI Tokio runtime to 4 threads, raised `OBSERVATION_WALK_BUDGET` to `5s`, added reconnectable `SHARED_CONNECTION`, and honored `AX_READINESS_BUDGET` during cold accessibility initialization.
  - Added direct `AtspiIdentity` addressing (`direct_accessible_for`) across actuation, focus, typing, value writes, bounds lookup, and `read_element_state`, falling back to dual-unique `ElementRefetchSignature` recovery (`refetch_stale_element`) on stale D-Bus object paths.
  - Batched per-node property reads concurrently with `tokio::join!`, batched child discovery via `GetChildren` (up to `GET_CHILDREN_BATCH_LIMIT`), read `description`, `expanded`, `id`, `xml-roles`, and `DocURL`, replaced `Action.GetActions()` with `n_actions()` + concurrent `get_name(0..n)`, and skipped full-tree `element_bounds_for_visited` on `app_context: true` reads.
  - Skipped `org.a11y.atspi.Text` on non-editable structural containers with children, stripped `U+FFFC` placeholders from non-editable labels/text, and deduplicated whitespace-equivalent `value` vs `name`.
- **`atspi/projection.rs`, `atspi/cache.rs`, `atspi/revision.rs`**:
  - Added `project_app_nodes` (`app-tree-v1`) with `ProjectionMode::App` so pre-walk `element_index` and boilerplate/inherited AT-SPI actions do not block collapsing empty layout wrappers or deduplicating split static text under parent labels, while keeping `compact()` (`accessibility-v1`) behavior unchanged.
  - Filtered generated Chromium Views IDs (`view_\d+`) in `is_semantic_accessible_id`, promoted surviving live non-Window/non-Frame nodes (excluding disabled menu items) to contiguous top-down indices `0..k`, and added `ElementRefetchSignature` and `StaleAtspiElement` support.

### 2. Off-screen wheel reveal, input delivery, CJK typing, and Xlib safety (`platform-linux/src/input/`, `tools/impl_.rs`, `cua-driver-core`)
- **`input/mod.rs` & `input/keymap_barrier.rs`**:
  - Added RAII `OwnedDisplay` backed by `open_display()` (`XInitThreads()` initialization) and synchronized `IgnoreXErrorsGuard` around `XSetErrorHandler`.
  - Added `is_window_point_unoccluded` using `occluding_window`, fixed Unicode scalar keysym handling and key-name aliases, and added spare-keycode chunking plus clipboard-paste foreground fallback (`paste_text_foreground`) for CJK/Unicode text.
- **`tools/impl_.rs` & `cua-driver-core/src/computer_use/action.rs`**:
  - Added `desktop_hid_action_record()` across desktop and foreground XTest actions, and updated `cua-driver-core` delivery classification for proven `LinuxUinput` (Background/Foreground), `LinuxPty` (Background), and `LinuxXTest` (Foreground) transports.
  - Implemented native Linux `PasteTool` (`LinuxClipboard` save/set/`Ctrl+V` or terminal `Ctrl+Shift+V`/80ms settle/restore), `SelectTextTool` (AT-SPI `Text` Unicode character-offset selection), and `SetValueTool` `5 × 40ms` readback polling + toggle/radio support + foreground keyboard fallback.
  - Added pane-aware bounded directional wheel reveal (`wheel_reveal_plan` + `try_wheel_reveal_element`, up to `8 × 6` ticks with early exit and occlusion guard) after AT-SPI `Component.ScrollTo`, kept decorative cursor-glide lookups read-only, ran foreground click reveal inside `with_x11_foreground`, and mapped typed `StaleAtspiElement`, `ElementNotVisible`, `TargetOccluded`, `PopupKeyboardGrab`, and `PointOutsideWindow` errors cleanly in `linux_input_error`.

### 3. X11 window/app discovery and capture fast path (`platform-linux/src/{x11,installed_apps,capture}.rs`, `cua-driver-core`)
- **`x11/mod.rs`, `installed_apps.rs`, `tools/impl_.rs`, `cua-driver-core/src/computer_use.rs`**:
  - Filtered `_NET_WM_WINDOW_TYPE` shell windows and `SKIP_TASKBAR` entries, reported `minimized` state and `active_window_xid()`, folded multi-PID running apps onto their primary window PID in `ListAppsTool`, scanned XDG/Flatpak/Snap `.desktop` directories recursively with `StartupWMClass` and `parse_xdg_exec_command`, filtered Linux background daemons in `get_state`, gated `/usr/`/`/opt/` `is_cli` checks to macOS, and forwarded `launch_path` + `bundle_id` on Linux app launch.
- **`capture.rs`**:
  - Added persistent `XShmSession` -> `XGetImageSession` root-window capture reuse before falling back to external capture tools.

## Validation

1. Local workspace & native checks: `corepack pnpm install --frozen-lockfile --ignore-scripts`, `npm run build`, `npm run typecheck`, `npm test`, `npm run test:contracts`, `npm run smoke:mcp`, `npm run check:native`, `cua-contract-gen all --check`, macOS Rust unit tests (`cua-driver-contract`, `cua-driver-core`, `cua-driver-sdk`), and Ubuntu 22.04 `x86_64` container Rust unit tests (`platform-linux --lib`, `cua-driver-core`, `cua-driver-contract`) + release `libcua_driver_sdk.so` build.
2. See [release history](../histories/2026-12-12-release-0.32.0-preparation.md) for the aligned `0.32.0` preparation checklist and validation record.
