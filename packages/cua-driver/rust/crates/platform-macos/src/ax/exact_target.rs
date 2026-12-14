//! Fresh exact-target acquisition for background input decisions.
//!
//! Gathers the facts [`cua_driver_core::background_input`] needs about one
//! requested `(pid, CGWindowID)` immediately before a background mutation:
//! WindowServer ownership, fresh `AXWindows` membership (mapped through
//! `_AXUIElementGetWindow`), minimized/hidden state, competing same-pid AX
//! top-level keyboard destinations, and addressed-element ancestry. All reads are
//! bounded and fail closed — an unreadable fact never unlocks a route.

use core_foundation::base::{CFEqual, CFRelease, CFRetain, CFTypeRef};
use cua_driver_core::background_input::{
    BackgroundTargetFacts, ElementAncestry, WindowServerOwnership,
};
use std::collections::HashSet;
use std::time::{Duration, Instant};

use super::bindings::{
    _AXUIElementGetWindow, ax_get_window_id, copy_ax_windows_with_status, copy_bool_attr,
    copy_bool_attr_with_status, copy_children_with_status, copy_element_attr,
    copy_remote_window_for_id, copy_string_attr, focused_element_of_pid, kAXErrorSuccess,
    AXUIElementCreateApplication, AXUIElementGetPid, AXUIElementRef,
    AXUIElementSetMessagingTimeout,
};
use super::tree::AXIdentity;
use crate::windows::{all_windows, resolve_window_owner, WindowOwner};

/// Bounded `AXParent` ascent to the nearest window or sheet.
/// Deep React/Electron web trees regularly exceed 40 DOM levels.
const MAX_ANCESTRY_DEPTH: usize = 128;

unsafe fn direct_element_window_id(element: AXUIElementRef) -> Option<u32> {
    let mut window_id = 0;
    if _AXUIElementGetWindow(element, &mut window_id) == kAXErrorSuccess && window_id != 0 {
        return Some(window_id);
    }
    let window = copy_element_attr(element, "AXWindow")?;
    let window_id = ax_get_window_id(window);
    CFRelease(window as CFTypeRef);
    window_id
}

/// Resolve the CGWindowID of the top-level AX window that owns `element`.
///
/// Prefers the nearest `AXWindow`/`AXSheet` ancestor. Hosted save-panel controls
/// can map to an internal native window instead of their enclosing sheet.
/// `None` means ancestry could not be proven — callers must
/// treat that as "not the requested window", never as a wildcard.
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef` for the duration of the call.
pub unsafe fn element_window_id(element: AXUIElementRef) -> Option<u32> {
    element_window_id_before(element, None)
}

unsafe fn element_window_id_before(
    element: AXUIElementRef,
    deadline: Option<Instant>,
) -> Option<u32> {
    let _ = AXUIElementSetMessagingTimeout(element, 0.5);
    let mut current: AXUIElementRef = element;
    let mut owned = false;
    let mut ancestor_candidate: Option<u32> = None;
    for _ in 0..MAX_ANCESTRY_DEPTH {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
        let timeout = deadline.map_or(0.5, |deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f32()
                .clamp(0.001, 0.05)
        });
        let _ = AXUIElementSetMessagingTimeout(current, timeout);
        match copy_string_attr(current, "AXRole").as_deref() {
            Some("AXWindow") | Some("AXSheet") => {
                let resolved = ax_get_window_id(current);
                if owned {
                    CFRelease(current as CFTypeRef);
                }
                return resolved;
            }
            Some("AXWebArea") => {
                if ancestor_candidate.is_none() {
                    ancestor_candidate = direct_element_window_id(current);
                }
            }
            Some("AXApplication") | None => break,
            _ => {}
        }
        let parent = copy_element_attr(current, "AXParent");
        if owned {
            if parent.is_none()
                && ancestor_candidate.is_none()
                && !deadline.is_some_and(|d| Instant::now() >= d)
            {
                ancestor_candidate = direct_element_window_id(current);
            }
            CFRelease(current as CFTypeRef);
            owned = false;
        }
        match parent {
            Some(parent) => {
                current = parent;
                owned = true;
            }
            None => break,
        }
    }
    if owned {
        if ancestor_candidate.is_none() && !deadline.is_some_and(|d| Instant::now() >= d) {
            ancestor_candidate = direct_element_window_id(current);
        }
        CFRelease(current as CFTypeRef);
    }
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return ancestor_candidate;
    }
    direct_element_window_id(element).or(ancestor_candidate)
}

unsafe fn has_owner(element: AXUIElementRef, pid: i32) -> bool {
    let mut owner = 0;
    pid > 0 && AXUIElementGetPid(element, &mut owner) == kAXErrorSuccess && owner == pid
}

// A menu proof can only fill a missing window binding, never contradict a live
// one. In particular an attached sheet is still its own exact target.
fn addressed_ancestry(
    same_owner: bool,
    window_id: u32,
    resolved: Option<u32>,
    app_menu: impl FnOnce() -> bool,
) -> ElementAncestry {
    if !same_owner {
        return ElementAncestry::Unproven;
    }
    match resolved {
        Some(id) if id == window_id => ElementAncestry::ProvenDescendant,
        Some(_) => ElementAncestry::OutsideTargetWindow,
        None if app_menu() => ElementAncestry::ProvenAppMenu,
        None => ElementAncestry::Unproven,
    }
}

unsafe fn is_app_menu(
    element: AXUIElementRef,
    app: AXUIElementRef,
    pid: i32,
    window_id: u32,
) -> bool {
    let mut owner = 0;
    if AXUIElementGetPid(element, &mut owner) != kAXErrorSuccess
        || owner != pid
        || !matches!(
            copy_string_attr(element, "AXRole").as_deref(),
            Some("AXMenuBarItem" | "AXMenuItem" | "AXMenu")
        )
        || super::bindings::focused_window_id_of_pid(pid) != Some(window_id)
    {
        return false;
    }
    if super::menu::contains(pid, element) {
        return true;
    }
    let Some(bar) = copy_element_attr(app, "AXMenuBar") else {
        return false;
    };
    let _ = AXUIElementSetMessagingTimeout(bar, 0.1);
    let valid_bar = AXUIElementGetPid(bar, &mut owner) == kAXErrorSuccess
        && owner == pid
        && copy_string_attr(bar, "AXRole").as_deref() == Some("AXMenuBar");
    CFRetain(element as CFTypeRef);
    let mut current = element;
    let mut matched = false;
    if valid_bar {
        for _ in 0..MAX_ANCESTRY_DEPTH {
            let _ = AXUIElementSetMessagingTimeout(current, 0.1);
            if CFEqual(current as CFTypeRef, bar as CFTypeRef) != 0 {
                matched = true;
                break;
            }
            let Some(parent) = copy_element_attr(current, "AXParent") else {
                break;
            };
            CFRelease(current as CFTypeRef);
            current = parent;
        }
    }
    CFRelease(current as CFTypeRef);
    CFRelease(bar as CFTypeRef);
    matched
}

/// The process's focused AX element, but only when it provably belongs to the
/// requested window. Returns a retained element the caller must release.
///
/// This is the only focused-element reader background window-scoped keyboard
/// paths may use: a PID-global focused element can belong to a sibling window,
/// and sibling state must never address or confirm the requested target.
///
/// # Safety
///
/// Caller must `CFRelease` the returned element.
pub unsafe fn focused_element_in_window(pid: i32, window_id: u32) -> Option<AXUIElementRef> {
    focused_element_in_window_before(pid, window_id, None)
}

pub(crate) unsafe fn focused_element_in_window_before(
    pid: i32,
    window_id: u32,
    deadline: Option<Instant>,
) -> Option<AXUIElementRef> {
    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return None;
    }
    let Some(element) = focused_element_of_pid(pid) else {
        return focused_text_descendant(pid, window_id, deadline);
    };
    if has_owner(element, pid)
        && element_window_id_before(element, deadline) == Some(window_id)
        && !deadline.is_some_and(|end| Instant::now() >= end)
    {
        // Only search inside the proven focused window. A non-editable web
        // root or an unfocused group can stand in for its focused text field.
        let container = match copy_string_attr(element, "AXRole").as_deref() {
            Some("AXGroup") => copy_bool_attr(element, "AXFocused") == Some(false),
            Some("AXWebArea" | "AXWindow") => copy_bool_attr(element, "AXEditable") != Some(true),
            _ => false,
        };
        if container {
            CFRelease(element as CFTypeRef);
            return focused_text_descendant(pid, window_id, deadline);
        }
        Some(element)
    } else {
        CFRelease(element as CFTypeRef);
        None
    }
}

/// Resolve a ViewBridge keyboard receiver without changing the logical window target.
pub(crate) unsafe fn keyboard_recipient_pid(
    pid: i32,
    window_id: Option<u32>,
    explicit_element: Option<usize>,
) -> anyhow::Result<i32> {
    use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};

    let Some(wid) = window_id else {
        return Ok(pid);
    };
    let element = match explicit_element {
        Some(ptr) => AXIdentity::retained(ptr as AXUIElementRef),
        None => {
            let Some(ptr) = focused_element_in_window(pid, wid) else {
                return Ok(pid);
            };
            let element = AXIdentity::retained(ptr);
            CFRelease(ptr as CFTypeRef);
            element
        }
    };
    let ptr = element.as_ptr() as AXUIElementRef;
    let _ = AXUIElementSetMessagingTimeout(ptr, 0.1);
    let Some(actual_pid) = super::bindings::actual_pid_of_element(ptr)
        .map_err(|error| anyhow::anyhow!("keyboard receiver query failed: {error}"))?
    else {
        return Ok(pid);
    };
    if actual_pid == pid {
        return Ok(pid);
    }

    // Open/Save fields can expose the app PID while their key events belong to
    // an auxiliary process. Admit only the same focused, exact-window AX object.
    let mut owner = 0;
    let focused = focused_element_in_window(pid, wid).map(|focused| {
        let same = CFEqual(focused as CFTypeRef, ptr as CFTypeRef) != 0;
        CFRelease(focused as CFTypeRef);
        same
    });
    if AXUIElementGetPid(ptr, &mut owner) != kAXErrorSuccess
        || owner != pid
        || element_window_id(ptr) != Some(wid)
        || copy_bool_attr(ptr, "AXFocused") != Some(true)
        || focused != Some(true)
        || !crate::windows::window_info_by_id(wid).is_some_and(|window| window.pid == pid)
    {
        anyhow::bail!("keyboard receiver no longer belongs to the focused target window");
    }
    let auxiliary = NSRunningApplication::runningApplicationWithProcessIdentifier(actual_pid)
        .is_some_and(|app| {
            !app.isTerminated()
                && app.isFinishedLaunching()
                && app.activationPolicy() == NSApplicationActivationPolicy::Prohibited
        });
    if !auxiliary {
        anyhow::bail!("keyboard receiver is not a live auxiliary process");
    }
    Ok(actual_pid)
}

// WKWebView can expose AXFocused on its input while the application's
// AXFocusedUIElement is empty. Never infer focus from a cached observation.
unsafe fn focused_text_descendant(
    pid: i32,
    window_id: u32,
    deadline: Option<Instant>,
) -> Option<AXUIElementRef> {
    let local_deadline = Instant::now() + Duration::from_millis(300);
    let deadline = deadline.map_or(local_deadline, |deadline| deadline.min(local_deadline));
    if Instant::now() >= deadline {
        return None;
    }
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return None;
    }
    let _ = AXUIElementSetMessagingTimeout(app, 0.05);
    let root = copy_element_attr(app, "AXFocusedWindow");
    CFRelease(app as CFTypeRef);
    let root = root?;
    let identity = AXIdentity::retained(root);
    CFRelease(root as CFTypeRef);
    if !has_owner(root, pid) || ax_get_window_id(root) != Some(window_id) {
        return None;
    }
    const MAX_FOCUS_SCAN_NODES: usize = 2048;
    let mut pending = vec![(identity, 0)];
    let mut visited = HashSet::new();
    let mut focused: Option<AXIdentity> = None;
    while let Some((identity, depth)) = pending.pop() {
        if !visited.insert(identity.clone()) {
            continue;
        }
        if visited.len() > MAX_FOCUS_SCAN_NODES || Instant::now() >= deadline {
            return None;
        }
        let element = identity.as_ptr() as AXUIElementRef;
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .as_secs_f32()
            .clamp(0.001, 0.025);
        let _ = AXUIElementSetMessagingTimeout(element, timeout);
        let mut owner = 0;
        if AXUIElementGetPid(element, &mut owner) != kAXErrorSuccess || owner <= 0 {
            return None;
        }
        let focus = copy_bool_attr_with_status(element, "AXFocused");
        if !focus.complete {
            return None;
        }
        if focus.value == Some(true) {
            let role = copy_string_attr(element, "AXRole")?;
            if matches!(
                role.as_str(),
                "AXTextField" | "AXTextArea" | "AXSearchField" | "AXComboBox"
            ) {
                // A window can contain remote helper containers. Only the final
                // editable destination must belong to this process and window.
                if owner != pid
                    || focused.is_some()
                    || element_window_id_before(element, Some(deadline)) != Some(window_id)
                {
                    return None;
                }
                focused = Some(identity.clone());
            }
        }
        let children = copy_children_with_status(element);
        let children_owned: Vec<_> = children
            .elements
            .into_iter()
            .map(|child| {
                let identity = AXIdentity::retained(child);
                CFRelease(child as CFTypeRef);
                identity
            })
            .collect();
        if !children.complete
            || (depth >= MAX_ANCESTRY_DEPTH && !children_owned.is_empty())
            || pending.len() + children_owned.len() + visited.len() > MAX_FOCUS_SCAN_NODES
        {
            return None;
        }
        pending.extend(children_owned.into_iter().map(|child| (child, depth + 1)));
    }
    let focused = focused?;
    let element = focused.as_ptr() as AXUIElementRef;
    if Instant::now() >= deadline
        || super::bindings::focused_window_id_of_pid(pid) != Some(window_id)
        || copy_bool_attr(element, "AXFocused") != Some(true)
        || element_window_id_before(element, Some(deadline)) != Some(window_id)
        || Instant::now() >= deadline
    {
        return None;
    }
    CFRetain(element as CFTypeRef);
    Some(element)
}

fn keyboard_focus_matches_target(pid: i32, window_id: u32) -> bool {
    if super::bindings::focused_window_id_of_pid(pid) != Some(window_id) {
        return false;
    }
    unsafe {
        let Some(element) = focused_element_in_window(pid, window_id) else {
            return false;
        };
        let focused = copy_bool_attr(element, "AXFocused") == Some(true);
        CFRelease(element as CFTypeRef);
        focused
    }
}

pub(crate) fn validate_keyboard_target(pid: i32, window_id: u32) -> anyhow::Result<()> {
    use cua_driver_core::background_input::{
        decide_background_input, BackgroundAction, BackgroundInputDecision, ExactWindowTarget,
    };
    match decide_background_input(
        ExactWindowTarget { pid, window_id },
        &gather_background_facts(pid, window_id, None),
        BackgroundAction::GenericKey,
    ) {
        BackgroundInputDecision::Execute { .. } => Ok(()),
        BackgroundInputDecision::Refuse(refusal) => {
            anyhow::bail!("{}: {}", refusal.code, refusal.reason)
        }
    }
}

/// One fresh AX window or attached sheet: its mapped ID, minimized state, and
/// (when the surface is a proven attached modal `AXSheet`) its root window ID.
/// `minimized: None` means the attribute could not be read — unknown, not
/// "not minimized".
struct AxWindowRecord {
    window_id: u32,
    minimized: Option<bool>,
    attached_to_window_id: Option<u32>,
}

unsafe fn sheet_root_window_id(window: AXUIElementRef, window_id: u32) -> Option<u32> {
    if copy_string_attr(window, "AXRole").as_deref() != Some("AXSheet") {
        return None;
    }
    let parent = copy_element_attr(window, "AXParent")?;
    let _ = AXUIElementSetMessagingTimeout(parent, 0.2);
    let parent_id = ax_get_window_id(parent);
    CFRelease(parent as CFTypeRef);
    parent_id.filter(|&id| id != window_id)
}

fn attached_sheet_record(
    window_id: Option<u32>,
    root_window_id: Option<u32>,
    records: &[AxWindowRecord],
) -> Option<AxWindowRecord> {
    let window_id = window_id?;
    let root_window_id = root_window_id?;
    if records.iter().any(|record| record.window_id == window_id) {
        return None;
    }
    let root = records
        .iter()
        .find(|record| record.window_id == root_window_id)?;
    Some(AxWindowRecord {
        window_id,
        // Attached sheets minimize with their proven root window.
        minimized: root.minimized,
        attached_to_window_id: Some(root_window_id),
    })
}

/// Read `AXMinimized`, treating an on-screen dialog/sheet that explicitly does
/// not support `AXMinimized` (`complete && value.is_none()`) as not minimized.
/// Any timeout or AX error (`!complete`) stays `None` (fail closed).
unsafe fn window_minimized_state(window: AXUIElementRef, window_id: u32) -> Option<bool> {
    let read = copy_bool_attr_with_status(window, "AXMinimized");
    if read.value.is_some() {
        return read.value;
    }
    if read.complete
        && crate::windows::window_info_by_id(window_id).is_some_and(|info| info.is_on_screen)
    {
        return Some(false);
    }
    None
}

/// Map fresh AXWindows, proven sheets, and an exactly recovered remote window.
/// An unmapped window or incomplete attachment discovery cannot unlock input.
unsafe fn ax_window_records(
    app: AXUIElementRef,
    pid: i32,
    target_window_id: u32,
) -> Vec<AxWindowRecord> {
    let windows_read = copy_ax_windows_with_status(app);
    let windows = windows_read.elements;
    let mut records: Vec<_> = windows
        .iter()
        .filter_map(|&window| {
            ax_get_window_id(window).map(|window_id| AxWindowRecord {
                window_id,
                minimized: window_minimized_state(window, window_id),
                attached_to_window_id: sheet_root_window_id(window, window_id),
            })
        })
        .collect();
    let all_windows_mapped = records.len() == windows.len();
    if !records
        .iter()
        .any(|record| record.window_id == target_window_id)
    {
        for attribute in ["AXFocusedWindow", "AXMainWindow"] {
            if let Some(window) = copy_element_attr(app, attribute) {
                let _ = AXUIElementSetMessagingTimeout(window, 0.5);
                if ax_get_window_id(window) == Some(target_window_id) {
                    records.push(AxWindowRecord {
                        window_id: target_window_id,
                        minimized: window_minimized_state(window, target_window_id),
                        attached_to_window_id: sheet_root_window_id(window, target_window_id),
                    });
                    CFRelease(window as CFTypeRef);
                    break;
                }
                CFRelease(window as CFTypeRef);
            }
        }
    }
    let target_missing = !records
        .iter()
        .any(|record| record.window_id == target_window_id);
    let target_needs_sheet_link = records.len() > 1
        && records.iter().any(|record| {
            record.window_id == target_window_id && record.attached_to_window_id.is_none()
        });
    if windows_read.complete && (target_missing || target_needs_sheet_link) {
        let (sheets, complete) = super::sheets::copy_attached_sheets(&windows);
        if complete {
            let all_sheets_mapped = sheets.iter().all(|sheet| {
                sheet.window_id.is_some()
                    && sheet.root_window_id.is_some_and(|root_id| {
                        records.iter().any(|record| record.window_id == root_id)
                    })
            });
            for sheet in sheets {
                if let (Some(sheet_wid), Some(root_wid)) = (sheet.window_id, sheet.root_window_id) {
                    if let Some(existing) = records
                        .iter_mut()
                        .find(|record| record.window_id == sheet_wid)
                    {
                        if existing.attached_to_window_id.is_none() && root_wid != sheet_wid {
                            existing.attached_to_window_id = Some(root_wid);
                        }
                        continue;
                    }
                }
                if let Some(record) =
                    attached_sheet_record(sheet.window_id, sheet.root_window_id, &records)
                {
                    records.push(record);
                }
            }
            if all_windows_mapped
                && all_sheets_mapped
                && !records
                    .iter()
                    .any(|record| record.window_id == target_window_id)
            {
                if let Some(window) = copy_remote_window_for_id(pid, target_window_id, None) {
                    let _ = AXUIElementSetMessagingTimeout(window, 0.5);
                    records.push(AxWindowRecord {
                        window_id: target_window_id,
                        minimized: window_minimized_state(window, target_window_id),
                        attached_to_window_id: sheet_root_window_id(window, target_window_id),
                    });
                    CFRelease(window as CFTypeRef);
                }
            }
        }
    }
    for window in windows {
        CFRelease(window as CFTypeRef);
    }
    records
}

/// Count independently AX-mapped, non-minimized sibling top-level windows.
///
/// WindowServer may expose several layer-0 compositor surfaces for one native
/// Electron, Tauri, or WebKit window. A raw same-pid CGWindow row is therefore
/// not enough to prove another process-scoped keyboard destination. Requiring a
/// fresh `AXWindows` mapping preserves the fail-closed two-window guard while
/// ignoring render surfaces that cannot independently become the AX key window.
fn count_competing_keyboard_destinations(
    pid: i32,
    target_window_id: u32,
    window_server_rows: impl IntoIterator<Item = (i32, u32)>,
    ax_records: &[AxWindowRecord],
) -> usize {
    // When target_window_id is a proven modal AXSheet attached to root_id,
    // AppKit modally blocks keyboard input to root_id while the sheet is open.
    // Exclude only that blocked parent; unrelated sibling windows still compete.
    let blocked_sheet_parent = ax_records
        .iter()
        .find(|record| record.window_id == target_window_id)
        .and_then(|record| record.attached_to_window_id);
    window_server_rows
        .into_iter()
        .filter(|(owner_pid, window_id)| {
            *owner_pid == pid
                && *window_id != target_window_id
                && blocked_sheet_parent != Some(*window_id)
                && ax_records
                    .iter()
                    .any(|record| record.window_id == *window_id && record.minimized != Some(true))
        })
        .count()
}

/// Gather fresh background-input facts for one `(pid, window_id)` target.
///
/// `element_ptr` is an optional retained `AXUIElementRef` (as `usize`) for an
/// explicitly addressed element; the caller must keep it retained for the
/// duration of this call. Blocking: performs one CGWindowList enumeration and
/// bounded AX reads. Call from a blocking context immediately before deciding.
pub fn gather_background_facts(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
) -> BackgroundTargetFacts {
    let window_server = match resolve_window_owner(pid, window_id) {
        WindowOwner::SamePid => WindowServerOwnership::SamePid,
        WindowOwner::Unknown => WindowServerOwnership::NotFound,
        WindowOwner::ForeignPid { owner_pid, .. } => {
            WindowServerOwnership::ForeignPid { owner_pid }
        }
    };

    // SAFETY: the application element is created and released here; window
    // elements are released inside ax_window_records; the caller guarantees
    // element_ptr stays retained.
    let (records, app_hidden, element) = unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            (
                Vec::new(),
                None,
                element_ptr.map(|_| ElementAncestry::Unproven),
            )
        } else {
            let _ = AXUIElementSetMessagingTimeout(app, 1.0);
            // Electron/Chromium apps may need per-process-lifetime enablement
            // before their AX windows and subtrees are materialized.
            super::enablement::ensure_chromium_ax_enabled(pid, app, None);
            let _ = AXUIElementSetMessagingTimeout(app, 1.0);
            let records = ax_window_records(app, pid, window_id);
            let app_hidden = copy_bool_attr(app, "AXHidden");
            let element = element_ptr.map(|ptr| {
                let element = ptr as AXUIElementRef;
                let same_owner = has_owner(element, pid);
                let resolved = same_owner.then(|| element_window_id(element)).flatten();
                addressed_ancestry(same_owner, window_id, resolved, || {
                    is_app_menu(element, app, pid, window_id)
                })
            });
            CFRelease(app as CFTypeRef);
            (records, app_hidden, element)
        }
    };

    let target = records.iter().find(|record| record.window_id == window_id);
    let competing_keyboard_destinations = count_competing_keyboard_destinations(
        pid,
        window_id,
        all_windows()
            .iter()
            .map(|window| (window.pid, window.window_id)),
        &records,
    );

    // `decide_background_input` only consults `keyboard_focus_matches_target`
    // when same-pid sibling windows compete for process-scoped keyboard input.
    // Skipping the AX focus probe when there are zero competing destinations
    // avoids redundant cross-process AX walks on single-window Electron/web apps.
    let keyboard_focus_matches_target = if competing_keyboard_destinations > 0 {
        keyboard_focus_matches_target(pid, window_id)
    } else {
        false
    };

    BackgroundTargetFacts {
        window_server,
        ax_window_present: target.is_some(),
        target_minimized: target.and_then(|record| record.minimized),
        app_hidden,
        competing_keyboard_destinations,
        keyboard_focus_matches_target,
        element: element.unwrap_or(ElementAncestry::NotAddressed),
    }
}

#[cfg(test)]
mod tests {
    use super::{attached_sheet_record, count_competing_keyboard_destinations, AxWindowRecord};

    #[test]
    fn menu_proof_never_overrides_a_foreign_owner_or_sibling_window() {
        use super::{addressed_ancestry, ElementAncestry::*};
        let unexpected = || panic!("menu fallback is not permitted");
        assert_eq!(
            addressed_ancestry(false, 10, Some(10), unexpected),
            Unproven
        );
        assert_eq!(addressed_ancestry(false, 10, None, unexpected), Unproven);
        assert_eq!(
            addressed_ancestry(true, 10, Some(11), unexpected),
            OutsideTargetWindow
        );
        assert_eq!(
            addressed_ancestry(true, 10, Some(10), unexpected),
            ProvenDescendant
        );
        assert_eq!(addressed_ancestry(true, 10, None, || false), Unproven);
        assert_eq!(addressed_ancestry(true, 10, None, || true), ProvenAppMenu);
    }

    #[test]
    fn windowless_keyboard_delivery_does_not_follow_an_unbound_element() {
        assert_eq!(
            unsafe { super::keyboard_recipient_pid(42, None, Some(usize::MAX)) }.unwrap(),
            42
        );
    }

    fn ax_window(window_id: u32, minimized: Option<bool>) -> AxWindowRecord {
        AxWindowRecord {
            window_id,
            minimized,
            attached_to_window_id: None,
        }
    }

    #[test]
    fn attached_modal_sheet_excludes_only_its_blocked_parent_from_keyboard_competition() {
        let sheet = AxWindowRecord {
            window_id: 11,
            minimized: Some(false),
            attached_to_window_id: Some(10),
        };
        let parent = ax_window(10, Some(false));
        let unrelated = ax_window(12, Some(false));

        // Targeting the attached sheet with only its parent open: 0 competing destinations.
        assert_eq!(
            count_competing_keyboard_destinations(42, 11, [(42, 10), (42, 11)], &[parent, sheet]),
            0
        );
        // Targeting the parent while its sheet is open: sheet still competes (fail-closed).
        let parent2 = ax_window(10, Some(false));
        let sheet2 = AxWindowRecord {
            window_id: 11,
            minimized: Some(false),
            attached_to_window_id: Some(10),
        };
        assert_eq!(
            count_competing_keyboard_destinations(42, 10, [(42, 10), (42, 11)], &[parent2, sheet2]),
            1
        );
        // Targeting the attached sheet when an unrelated 3rd window exists: still competes.
        let parent3 = ax_window(10, Some(false));
        let sheet3 = AxWindowRecord {
            window_id: 11,
            minimized: Some(false),
            attached_to_window_id: Some(10),
        };
        assert_eq!(
            count_competing_keyboard_destinations(
                42,
                11,
                [(42, 10), (42, 11), (42, 12)],
                &[parent3, sheet3, unrelated]
            ),
            1
        );
    }

    #[test]
    fn mapped_sheet_inherits_only_its_proven_roots_minimized_state() {
        for minimized in [Some(false), Some(true), None] {
            let records = [ax_window(10, minimized), ax_window(20, Some(false))];
            let sheet = attached_sheet_record(Some(11), Some(10), &records).unwrap();
            assert_eq!(sheet.window_id, 11);
            assert_eq!(sheet.minimized, minimized);
        }
    }

    #[test]
    fn unmapped_or_duplicate_sheet_cannot_add_a_target() {
        let records = [ax_window(10, Some(false))];
        for (window, root) in [
            (None, Some(10)),
            (Some(11), None),
            (Some(11), Some(99)),
            (Some(10), Some(10)),
        ] {
            assert!(attached_sheet_record(window, root, &records).is_none());
        }
    }

    #[test]
    fn compositor_surfaces_do_not_create_keyboard_ambiguity() {
        let rows = [(42, 10), (42, 11), (42, 12), (42, 13), (42, 14), (42, 15)];
        let records = [ax_window(10, Some(false))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records),
            0
        );
    }

    #[test]
    fn independently_mapped_sibling_remains_ambiguous() {
        let rows = [(42, 10), (42, 11)];
        let records = [ax_window(10, Some(false)), ax_window(11, Some(false))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records),
            1
        );
    }

    #[test]
    fn minimized_mapped_sibling_is_not_a_keyboard_destination() {
        let rows = [(42, 10), (42, 11)];
        let records = [ax_window(10, Some(false)), ax_window(11, Some(true))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records),
            0
        );
    }

    #[test]
    fn unmapped_window_server_sibling_is_not_a_keyboard_destination() {
        let rows = [(42, 10), (42, 99), (7, 11)];
        let records = [ax_window(10, Some(false)), ax_window(11, Some(false))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records),
            0
        );
    }
}
