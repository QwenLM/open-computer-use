# Desktop inventory, observation delivery and output recovery

## Resolve a live application without changing its identity

An application read or action normally targets an existing process. The dispatcher
requests `list_apps` with `running_only` first. On a selector miss it requests the
full inventory **before** attempting a window-title match. Otherwise, a window
named after a stopped application could receive an action intended for that
application. `get_state` still requests the full inventory. Only `get_app` may
launch an application, and it must resolve the new live process after launch.

The platforms do not share a cache of executable names or process IDs:

- macOS matches canonical bundle paths before reading installed bundle metadata.
  Full and live results use the same merge and activation-policy rules.
- Windows keeps Start Menu shortcut resolution for live executable names and
  skips the installed-only WinRT package list. A full lookup still includes both.
- Linux filters process metadata reads by the X11 window owner set, retaining
  desktop entry names, IDs, `StartupWMClass` aliases and multi-process grouping.

## Separate capture, display and recovery

A programmatic read with `emit: false` consumes the captured tree in memory.
Without an explicit text limit it does not need the inline text cap or a native
spill file. Depth, element limits, session ownership and window lineage still
apply. Hidden reads do not advance the delivered revision. Visible reads retain
native truncation and explicit text budgets continue to apply to either mode.

The Node REPL separately bounds the text delivered for a whole cell. It keeps
both ends of long output, preserves image order and marks partially omitted
observations so a later read can restore context. When possible it saves the
captured text, not binary image data, to an exclusively created file in the
current session directory. The path is quoted for reuse. Raw capture limits
still apply: this is not a transcript of data discarded before rendering.

At most eight files of up to 16 MiB each are retained per session. Files request
mode `0600` on POSIX and inherit the session directory's permissions on Windows.
Reset and disposal attempt cleanup; locked files count toward the limit. A late
result cannot save output for a newer kernel generation. A normal concurrent
call is rejected; after cancellation a follow-up waits for the previous call's
terminal cleanup. Explicit search paths are preserved.

## Keep platform evidence local

macOS avoids redundant attribute probes only where the native result is
conclusive. A menu cannot override a conflicting process or window binding.
Text delivery rechecks focus identity; a short wait for missing focus does not
force a different control to become active. Date fields are written as a whole
on settable controls. Readback accepts equivalent, unambiguous year-first dates
without guessing local month/day order. A web accessibility echo is not proof
that the renderer committed a change. Local document edit tracking excludes
web URLs and remote file authorities.

Windows UIA and Linux AT-SPI keep their own settling and delivery rules. Neither
inherits AX-specific focus assumptions or the shorter macOS post-action timing.
