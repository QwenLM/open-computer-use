# Windows Browser Use Native Host registration and CUA browser ergonomics

## Windows Native Messaging Host registration

`@qwen-code/browser-use` previously limited automatic Native Messaging Host
registration to macOS and Linux, leaving Windows without a registered launcher,
manifest, or `HKCU` registry entry. On Windows, Chrome, Chromium/Chrome for
Testing, and Microsoft Edge discover Native Messaging hosts through per-user
registry keys rather than profile-directory JSON manifests.

`native-host-installer.ts` now supports `win32` alongside `darwin` and `linux`
via a shared `NATIVE_HOST_SUPPORTED_PLATFORMS` list in `bridge/protocol.ts`:

- **Launcher and manifest files**: Installed under
  `<homeDir>\.qwen\browser-use\` as `host.cmd` and `com.qwen.browser_use.json`,
  with immutable content-addressed Host copies under `hosts\<sha256>\native-host.mjs`.
- **Windows launcher safety**: `host.cmd` uses CRLF line endings, writes
  `REM qwen-browser-use native host` and `REM installation <json>` ownership
  and version markers, escapes `%` as `%%` for `cmd.exe`, forwards `%*`, and
  rejects `"`, `\r`, `\n`, and `\0` in launcher paths before touching disk.
- **Registry targets**: `HKCU` default (`(Default)`) `REG_SZ` values pointing
  to `com.qwen.browser_use.json` are registered via
  `%SystemRoot%\System32\reg.exe` (with `windowsHide: true`) for:
  - `HKCU\Software\Google\Chrome\NativeMessagingHosts\com.qwen.browser_use`
  - `HKCU\Software\Chromium\NativeMessagingHosts\com.qwen.browser_use` (also
    read by Chrome for Testing on Windows)
  - `HKCU\Software\Microsoft\Edge\NativeMessagingHosts\com.qwen.browser_use`
- **Locale-agnostic registry reads**: `parseWindowsRegDefaultOutput()` parses
  `reg.exe query <key> /ve` without assuming English `(Default)` or
  `(value not set)` strings, supporting localized default value names,
  tab/space delimiters, and `REG_SZ` / `REG_EXPAND_SZ` values, while
  distinguishing missing keys from access-denied errors.
- **Ownership and upgrade contracts**: Existing foreign registry entries,
  manifest files, and `host.cmd` launchers are never overwritten or deleted on
  `install`, `ensure`, or `uninstall`. Newer installed protocol versions still
  raise `NativeHostNewerError` instead of downgrading. Path comparisons on
  `win32` normalize separators and compare case-insensitively.
- **Profile descriptions**: `describeChromeProfiles()` scans `Local State` and
  `Local Extension Settings` under `LOCALAPPDATA` (or `<homeDir>\AppData\Local`
  when isolated by an explicit custom `homeDir`) for Google Chrome, Chrome for
  Testing, Chromium, and Microsoft Edge.

## Windows discovery and Native Host guards

Two Windows-specific edge cases in the bridge layer are fixed alongside
installer support:

- `removeDeadHost()` in `bridge/discovery.ts` unlinks the stale profile record
  and returns immediately on `win32`, avoiding `process.getuid()` and POSIX
  Unix-socket checks on Windows Named Pipes (`\\.\pipe\...`).
- `bridge/native-host/index.ts` disables the legacy protocol-2 Unix
  `bridge.sock` probe on `win32`, where protocol 2 never shipped.
- `disconnectedMessage()` in `bridge/transport/chrome-extension-transport.ts`
  checks `NATIVE_HOST_SUPPORTED_PLATFORMS` so Windows receives extension setup
  guidance rather than an unsupported-platform error, while unsupported
  platforms continue to fail fast.

## CUA browser facade error clarity and opt-out

In `@qwen-code/cua-sdk/computer-use`:

- When `browsers.list()` returns an empty inventory, `selectBrowser()` now
  reports a dedicated actionable error that preserves `Available browsers: []`
  while clarifying that Browser Use requires a Chromium browser running the
  Qwen Chrome extension with the Native Messaging host (not a CDP
  remote-debugging port), that `createBrowserTab()` cannot launch a browser
  process, and that desktop automation remains available via `cua.getApp(...)`.
- Hosts running in environments without Browser Use can opt out via
  `QWEN_CUA_DISABLE_BROWSER=1` (`1`, `true`, or `yes`, case-insensitive) or
  `createCua({ browserEnabled: false })`. When disabled, runtime documentation
  omits `getBrowser`, `getTab`, and `createBrowserTab`, and calling any of them
  rejects immediately without importing `@qwen-code/browser-use`. Default
  behavior is unchanged when unset.

## Validation boundaries

Cross-platform unit tests exercise Windows launcher generation, registry
ownership and uninstall behavior, locale-agnostic `reg.exe` output parsing,
Windows profile descriptions, stale Named Pipe record cleanup, and CUA browser
gating using an injectable `WindowsRegistry` interface. Real Windows end-to-end
verification (live `reg.exe` execution, Chrome/Edge spawning `host.cmd`, and
Named Pipe handshake with the extension) requires running on a Windows host
with Chrome, Chrome for Testing, or Edge and the extension loaded.
