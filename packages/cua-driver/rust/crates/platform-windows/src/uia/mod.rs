//! UI Automation (UIA) tree walking for Windows.
//!
//! Produces the same Markdown format as the macOS AX tree:
//!   `INDENT- [N] ControlType "Name" [value="..." id=... actions=[...]]`
//!   `INDENT- ControlType = "Value"` (non-indexed read-only elements)
//!
//! Uses IUIAutomation COM interface (available Windows 7+).
//! Uses one element-scoped IUIAutomationCacheRequest per visited node. Child
//! discovery is incremental, so the caller's depth/element limits are checked
//! before asking an out-of-process provider for more work.

use std::time::{Duration, Instant};

use windows::core::{Interface, BSTR};
use windows::Win32::Foundation::S_OK;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, ExpandCollapseState_Collapsed, ExpandCollapseState_Expanded,
    ExpandCollapseState_PartiallyExpanded, IAccessible, IUIAutomation, IUIAutomation2,
    IUIAutomationCacheRequest, IUIAutomationElement, IUIAutomationExpandCollapsePattern,
    IUIAutomationInvokePattern, IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern,
    IUIAutomationTreeWalker, ToggleState_Off, ToggleState_On, TreeScope_Element,
    UIA_AriaRolePropertyId, UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId,
    UIA_ControlTypePropertyId, UIA_ExpandCollapseExpandCollapseStatePropertyId,
    UIA_ExpandCollapsePatternId, UIA_FullDescriptionPropertyId, UIA_HasKeyboardFocusPropertyId,
    UIA_HelpTextPropertyId, UIA_InvokePatternId, UIA_IsEnabledPropertyId,
    UIA_IsOffscreenPropertyId, UIA_NamePropertyId, UIA_ProcessIdPropertyId,
    UIA_RangeValueIsReadOnlyPropertyId, UIA_RangeValueMaximumPropertyId,
    UIA_RangeValueMinimumPropertyId, UIA_RangeValuePatternId, UIA_RangeValueValuePropertyId,
    UIA_RuntimeIdPropertyId, UIA_ScrollPatternId, UIA_SelectionItemIsSelectedPropertyId,
    UIA_SelectionItemPatternId, UIA_TextPatternId, UIA_TogglePatternId,
    UIA_ToggleToggleStatePropertyId, UIA_ValueIsReadOnlyPropertyId, UIA_ValuePatternId,
    UIA_ValueValuePropertyId, UIA_WindowIsModalPropertyId,
};

pub mod cache;
pub mod fg_bypass;
pub mod projection;
pub mod revision;
pub mod scroll;
pub mod windows_enum;
pub use cache::ElementCache;
pub use windows_enum::enumerate_top_level_windows;

/// Default cap; callers can override via [`walk_tree_bounded`].
pub const DEFAULT_MAX_DEPTH: usize = 25;
/// Default cap; callers can override via [`walk_tree_bounded`].
pub const DEFAULT_MAX_TOTAL_ELEMENTS: usize = 5000;

/// UIA provider connection timeout (ms) configured via `IUIAutomation2`.
const UIA_CONNECTION_TIMEOUT_MS: u32 = 200;
/// UIA provider transaction timeout (ms) configured via `IUIAutomation2`.
const UIA_TRANSACTION_TIMEOUT_MS: u32 = 800;
/// Cooperative wall-clock budget for a single UIA observation walk.
const OBSERVATION_WALK_BUDGET: Duration = Duration::from_secs(5);

/// Create an `IUIAutomation` instance preferring `CUIAutomation8` (Windows 8+)
/// with bounded `IUIAutomation2` connection and transaction timeouts so a hung
/// provider cannot block indefinitely. Falls back to `CUIAutomation` if needed.
pub(crate) unsafe fn create_uia_automation() -> windows::core::Result<IUIAutomation> {
    let automation: IUIAutomation =
        match CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) {
            Ok(a) => a,
            Err(_) => CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?,
        };
    if let Ok(settings) = automation.cast::<IUIAutomation2>() {
        let _ = settings.SetConnectionTimeout(UIA_CONNECTION_TIMEOUT_MS);
        let _ = settings.SetTransactionTimeout(UIA_TRANSACTION_TIMEOUT_MS);
    }
    Ok(automation)
}

#[derive(Default)]
struct ObservationWalkBudget {
    started: Option<Instant>,
    exhausted: bool,
}

impl ObservationWalkBudget {
    fn admit(&mut self) -> bool {
        let started = self.started.get_or_insert_with(Instant::now);
        self.exhausted |= started.elapsed() >= OBSERVATION_WALK_BUDGET;
        !self.exhausted
    }

    fn remaining(&self) -> Duration {
        match self.started {
            Some(started) => OBSERVATION_WALK_BUDGET.saturating_sub(started.elapsed()),
            None => OBSERVATION_WALK_BUDGET,
        }
    }
}

// Historical aliases — referenced by the thin `walk_cached` shim that
// keeps the pre-#22865 call signature compiling. `walk_tree_bounded`
// reads from the caller-supplied caps instead.
#[allow(dead_code)]
const MAX_DEPTH: usize = DEFAULT_MAX_DEPTH;
#[allow(dead_code)]
const MAX_TOTAL_ELEMENTS: usize = DEFAULT_MAX_TOTAL_ELEMENTS;

/// A single node in the accessibility tree.
///
/// Same shape for the UIA primary path AND the MSAA fallback (used for
/// SAL/VCL window classes — see `msaa.rs`). MSAA-only fields use the
/// `_ptr is IAccessible` / `msaa_role = Some(...)` discriminator.
#[derive(Clone, Default)]
pub struct UiaNode {
    pub element_index: Option<usize>,
    pub control_type: String,
    pub name: Option<String>,
    pub value: Option<String>,
    pub automation_id: Option<String>,
    pub help_text: Option<String>,
    pub actions: Vec<String>,
    /// Cached UIA RuntimeId (`UIA_RuntimeIdPropertyId`) used for fast local
    /// cross-revision identity reconciliation.
    pub runtime_id: Option<Vec<i32>>,
    /// Enabled state reported by UIA. `None` is reserved for fallback
    /// backends that cannot establish it.
    pub enabled: Option<bool>,
    /// Toggle/selection state when the element exposes one of those patterns.
    pub selected: Option<bool>,
    /// Cached WindowPattern modality; absent when the provider does not expose it.
    pub modal: Option<bool>,
    /// Raw COM pointer (IUIAutomationElement for UIA path, IAccessible for
    /// MSAA path) as usize. Retained — `ElementCache` Drop releases it via
    /// the `kind`-appropriate vtable.
    pub element_ptr: usize,
    /// Screen-coordinate center, captured at walk time to avoid later COM calls.
    pub center_x: i32,
    pub center_y: i32,
    /// Full screen-coord rect (left, top, right, bottom). Available for
    /// elements that report a meaningful bounding box. Used by the click
    /// tool when `action:"expand"` needs the right-edge offset.
    pub rect: Option<(i32, i32, i32, i32)>,
    /// MSAA role code (e.g. 0x38 = `ROLE_SYSTEM_BUTTONDROPDOWN`). `Some`
    /// iff this node came from the MSAA walker — the click tool checks
    /// this to route `action:"expand"` to a right-edge SendInput click
    /// instead of an unsupported UIA pattern lookup.
    pub msaa_role: Option<i32>,
    /// Depth in the rendered markdown tree (matches the `lines` indent
    /// level). Defaults to 0 when the node came from a builder that
    /// doesn't track depth.
    pub depth: usize,
    /// `element_index` of the nearest actionable ancestor, if any.
    /// Mirrors the markdown's parent-of-this-row.
    pub parent_element_index: Option<usize>,
    /// True when this node is below a UIA Document control. Browser-owned
    /// consent chrome must never match renderer-controlled descendants.
    pub in_web_content: bool,
    /// Cached keyboard focus state (`UIA_HasKeyboardFocusPropertyId`).
    pub focused: Option<bool>,
    /// Cached full description (`UIA_FullDescriptionPropertyId`), useful for
    /// icon-only buttons and ARIA descriptions.
    pub full_description: Option<String>,
    /// Cached ARIA role (`UIA_AriaRolePropertyId`).
    pub aria_role: Option<String>,
    /// Cached expand/collapse state (`UIA_ExpandCollapseExpandCollapseStatePropertyId`).
    /// `Some(true)` = expanded/partially expanded, `Some(false)` = collapsed,
    /// `None` = leaf node or pattern unsupported.
    pub expanded: Option<bool>,
    /// Cached range minimum/maximum (`UIA_RangeValueMinimumPropertyId` / `MaximumPropertyId`).
    pub min_value: Option<f64>,
    pub max_value: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiaBackend {
    Uia,
    Msaa,
}

pub struct UiaTreeResult {
    pub tree_markdown: String,
    pub nodes: Vec<UiaNode>,
    pub backend: UiaBackend,
    pub complete: bool,
    pub truncated: bool,
    pub incomplete_notes: Vec<String>,
}

impl UiaTreeResult {
    pub fn read_complete(&self) -> bool {
        self.complete
            || (self.truncated
                && !self.incomplete_notes.is_empty()
                && self.incomplete_notes.iter().all(|note| {
                    matches!(
                        note.as_str(),
                        "uia_max_depth_reached"
                            | "uia_max_elements_reached"
                            | "uia_walk_budget_exceeded"
                    )
                }))
    }
}

pub(crate) fn partial_tree_result(
    mut nodes: Vec<UiaNode>,
    _lines: Vec<(usize, String)>,
    query: Option<&str>,
    note: &'static str,
) -> UiaTreeResult {
    // A timed-out worker generation is retired immediately after this result.
    // Its COM pointers and element indices therefore cannot be action bindings.
    // Keep the completed accessibility facts as display-only evidence.
    for node in &mut nodes {
        node.element_ptr = 0;
        node.element_index = None;
        node.parent_element_index = None;
        node.actions.clear();
    }
    let nodes = projection::project_nodes(nodes);
    let lines = nodes
        .iter()
        .map(|node| (node.depth, format_node_line(node)))
        .collect::<Vec<_>>();
    let raw = render_lines(&lines);
    UiaTreeResult {
        tree_markdown: query.map_or_else(|| raw.clone(), |query| filter_tree(&raw, query)),
        nodes,
        backend: UiaBackend::Uia,
        complete: false,
        truncated: false,
        incomplete_notes: vec![note.into()],
    }
}

/// Settle every COM reference retained by a completed walk. Actionable
/// pointers may be transferred into ElementCache; every other pointer must be
/// released here because UiaNode stores them as raw integers and has no Drop.
pub(crate) fn settle_node_bindings(
    nodes: &mut [UiaNode],
    backend: UiaBackend,
    actionable_transferred: bool,
) {
    for node in nodes {
        if node.element_ptr == 0 {
            continue;
        }
        let transferred = actionable_transferred && node.element_index.is_some();
        if !transferred {
            unsafe {
                match backend {
                    UiaBackend::Uia => {
                        drop(IUIAutomationElement::from_raw(node.element_ptr as *mut _));
                    }
                    UiaBackend::Msaa => {
                        drop(IAccessible::from_raw(node.element_ptr as *mut _));
                    }
                }
            }
        }
        node.element_ptr = 0;
    }
}

#[derive(Default)]
struct WalkStatus {
    complete: bool,
    truncated: bool,
    incomplete_notes: Vec<String>,
}

impl WalkStatus {
    fn complete() -> Self {
        Self {
            complete: true,
            ..Self::default()
        }
    }

    fn incomplete(&mut self, note: impl Into<String>) {
        self.complete = false;
        let note = note.into();
        if !self.incomplete_notes.contains(&note) {
            self.incomplete_notes.push(note);
        }
    }

    fn truncate(&mut self, note: &'static str) {
        self.truncated = true;
        self.incomplete(note);
    }
}

/// Walk the UIA tree for the window with the given HWND.
pub fn walk_tree(hwnd: u64, query: Option<&str>) -> UiaTreeResult {
    walk_tree_bounded(hwnd, query, DEFAULT_MAX_TOTAL_ELEMENTS, DEFAULT_MAX_DEPTH)
}

fn is_menu_control(control_type: &str) -> bool {
    matches!(control_type, "Menu" | "MenuBar" | "MenuItem")
}

fn exact_menu_path_matches(nodes: &[UiaNode], path: &[String]) -> Vec<usize> {
    let by_element_index: std::collections::HashMap<usize, usize> = nodes
        .iter()
        .enumerate()
        .filter_map(|(node_index, node)| node.element_index.map(|index| (index, node_index)))
        .collect();

    nodes
        .iter()
        .enumerate()
        .filter_map(|(node_index, node)| {
            if !is_menu_control(&node.control_type)
                || node.enabled == Some(false)
                || node.name.as_deref().map(str::trim) != path.last().map(String::as_str)
            {
                return None;
            }
            let mut lineage = Vec::new();
            let mut cursor = Some(node_index);
            while let Some(current) = cursor {
                let ancestor = &nodes[current];
                if is_menu_control(&ancestor.control_type) {
                    if let Some(name) = ancestor.name.as_deref().map(str::trim) {
                        if !name.is_empty() {
                            lineage.push(name);
                        }
                    }
                }
                cursor = ancestor
                    .parent_element_index
                    .and_then(|index| by_element_index.get(&index).copied());
            }
            lineage.reverse();
            lineage.dedup();
            (lineage == path.iter().map(String::as_str).collect::<Vec<_>>()).then_some(node_index)
        })
        .collect()
}

unsafe fn release_walk_nodes(nodes: Vec<UiaNode>) {
    use windows::Win32::UI::Accessibility::IAccessible;
    for node in nodes {
        if node.element_ptr == 0 {
            continue;
        }
        if node.msaa_role.is_some() {
            drop(IAccessible::from_raw(node.element_ptr as *mut _));
        } else {
            drop(IUIAutomationElement::from_raw(node.element_ptr as *mut _));
        }
    }
}

unsafe fn invoke_menu_element(element_ptr: usize, final_segment: bool) -> Result<(), String> {
    let element =
        std::mem::ManuallyDrop::new(IUIAutomationElement::from_raw(element_ptr as *mut _));
    if !final_segment {
        if let Ok(pattern) = element.GetCurrentPattern(UIA_ExpandCollapsePatternId) {
            if let Ok(expand) = pattern.cast::<IUIAutomationExpandCollapsePattern>() {
                return expand
                    .Expand()
                    .map_err(|error| format!("ExpandCollapse.Expand failed: {error}"));
            }
        }
    }
    if let Ok(pattern) = element.GetCurrentPattern(UIA_InvokePatternId) {
        if let Ok(invoke) = pattern.cast::<IUIAutomationInvokePattern>() {
            return invoke
                .Invoke()
                .map_err(|error| format!("InvokePattern.Invoke failed: {error}"));
        }
    }
    if final_segment {
        if let Ok(pattern) = element.GetCurrentPattern(UIA_SelectionItemPatternId) {
            if let Ok(selection) = pattern.cast::<IUIAutomationSelectionItemPattern>() {
                return selection
                    .Select()
                    .map_err(|error| format!("SelectionItem.Select failed: {error}"));
            }
        }
    }
    Err("element exposes no usable native menu pattern".into())
}

/// Resolve and invoke an exact application menu path from fresh UIA state at
/// every hop. No cached element index survives a menu mutation.
pub fn invoke_menu_path(hwnd: u64, path: &[String]) -> Result<(), String> {
    for depth in 0..path.len() {
        let result = walk_tree(hwnd, None);
        let matches = exact_menu_path_matches(&result.nodes, &path[..=depth]);
        let target_index = match matches.as_slice() {
            [index] => *index,
            [] => {
                unsafe { release_walk_nodes(result.nodes) };
                return Err(format!("menu path segment {depth} was not found"));
            }
            _ => {
                unsafe { release_walk_nodes(result.nodes) };
                return Err(format!("menu path segment {depth} is ambiguous"));
            }
        };
        let target = &result.nodes[target_index];
        let error = if target.enabled == Some(false) {
            Some(format!("menu path segment {depth} is disabled"))
        } else if target.msaa_role.is_some() {
            Some(format!(
                "menu path segment {depth} is exposed only through MSAA, not UI Automation"
            ))
        } else {
            unsafe { invoke_menu_element(target.element_ptr, depth + 1 == path.len()) }.err()
        };
        unsafe { release_walk_nodes(result.nodes) };
        if let Some(error) = error {
            return Err(format!("menu path segment {depth}: {error}"));
        }
        if depth + 1 != path.len() {
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
    }
    Ok(())
}

/// Walk the UIA tree with caller-supplied caps. `max_elements`/`max_depth`
/// truncate the walk and the rendered markdown identically. Issue #22865:
/// caps protect against Electron / large web apps that produce 10k+
/// element trees and blow context windows.
pub fn walk_tree_bounded(
    hwnd: u64,
    query: Option<&str>,
    max_elements: usize,
    max_depth: usize,
) -> UiaTreeResult {
    walk_tree_bounded_with_runtime_ids(hwnd, query, max_elements, max_depth, false)
}

pub fn walk_tree_bounded_with_runtime_ids(
    hwnd: u64,
    query: Option<&str>,
    max_elements: usize,
    max_depth: usize,
    collect_runtime_ids: bool,
) -> UiaTreeResult {
    unsafe {
        walk_tree_unsafe(
            hwnd,
            query,
            max_elements,
            max_depth,
            collect_runtime_ids,
            None,
        )
    }
}

/// Incremental variant used by the process-isolated Windows observation
/// worker. Every callback node is display-only (`element_ptr == 0`), so a
/// timed-out partial tree can be returned without exposing invalid bindings.
pub fn walk_tree_bounded_with_progress(
    hwnd: u64,
    query: Option<&str>,
    max_elements: usize,
    max_depth: usize,
    collect_runtime_ids: bool,
    progress: &mut dyn FnMut(UiaNode, String),
) -> UiaTreeResult {
    unsafe {
        walk_tree_unsafe(
            hwnd,
            query,
            max_elements,
            max_depth,
            collect_runtime_ids,
            Some(progress),
        )
    }
}

unsafe fn walk_tree_unsafe(
    hwnd: u64,
    query: Option<&str>,
    max_elements: usize,
    max_depth: usize,
    collect_runtime_ids: bool,
    progress: Option<&mut dyn FnMut(UiaNode, String)>,
) -> UiaTreeResult {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    walk_tree_initialized(
        hwnd,
        query,
        max_elements,
        max_depth,
        collect_runtime_ids,
        progress,
    )
}

/// The recording caller owns COM initialization through serialization and
/// release of every retained node binding.
pub(crate) unsafe fn walk_tree_for_recording(hwnd: u64) -> UiaTreeResult {
    walk_tree_initialized(
        hwnd,
        None,
        DEFAULT_MAX_TOTAL_ELEMENTS,
        DEFAULT_MAX_DEPTH,
        false,
        None,
    )
}

unsafe fn build_cache_request(
    automation: &IUIAutomation,
    collect_runtime_ids: bool,
) -> windows::core::Result<IUIAutomationCacheRequest> {
    // Fetch one visited element at a time. TreeScope_Subtree is deliberately
    // forbidden here: a provider may materialize an unbounded subtree before
    // our max_elements/max_depth/time-budget guards ever run.
    let cache_req = automation.CreateCacheRequest()?;

    for prop in &[
        UIA_ControlTypePropertyId,
        UIA_NamePropertyId,
        UIA_ValueValuePropertyId,
        UIA_ValueIsReadOnlyPropertyId,
        UIA_RangeValueValuePropertyId,
        UIA_RangeValueMinimumPropertyId,
        UIA_RangeValueMaximumPropertyId,
        UIA_RangeValueIsReadOnlyPropertyId,
        UIA_AutomationIdPropertyId,
        UIA_HelpTextPropertyId,
        UIA_FullDescriptionPropertyId,
        UIA_AriaRolePropertyId,
        UIA_IsEnabledPropertyId,
        UIA_HasKeyboardFocusPropertyId,
        UIA_IsOffscreenPropertyId,
        UIA_BoundingRectanglePropertyId,
        UIA_ToggleToggleStatePropertyId,
        UIA_SelectionItemIsSelectedPropertyId,
        UIA_ExpandCollapseExpandCollapseStatePropertyId,
        UIA_WindowIsModalPropertyId,
    ] {
        let _ = cache_req.AddProperty(*prop);
    }

    if collect_runtime_ids {
        let _ = cache_req.AddProperty(UIA_RuntimeIdPropertyId);
    }

    for pat in &[
        UIA_InvokePatternId,
        UIA_TogglePatternId,
        UIA_SelectionItemPatternId,
        UIA_ExpandCollapsePatternId,
        UIA_ValuePatternId,
        UIA_RangeValuePatternId,
        UIA_TextPatternId,
        UIA_ScrollPatternId,
    ] {
        let _ = cache_req.AddPattern(*pat);
    }

    let _ = cache_req.SetTreeScope(TreeScope_Element);

    // Apply control-view filter (same as ControlViewWalker).
    if let Ok(ctrl_cond) = automation.ControlViewCondition() {
        let _ = cache_req.SetTreeFilter(&ctrl_cond);
    }

    Ok(cache_req)
}

/// Lightweight root-only cache request without pattern queries.
///
/// Some Qt / Win32 modal dialogs (e.g. FreeCAD File/Preferences/Export dialogs)
/// time out or fail COM pattern queries when the root HWND is fetched with the
/// full 21-property / 8-pattern `CacheRequest`. Falling back to a minimal
/// window-property request lets `ControlViewWalker` descend into the dialog's
/// children instead of returning an empty tree.
unsafe fn build_lightweight_root_cache_request(
    automation: &IUIAutomation,
    collect_runtime_ids: bool,
) -> windows::core::Result<IUIAutomationCacheRequest> {
    let cache_req = automation.CreateCacheRequest()?;
    for prop in &[
        UIA_ControlTypePropertyId,
        UIA_NamePropertyId,
        UIA_AutomationIdPropertyId,
        UIA_IsEnabledPropertyId,
        UIA_HasKeyboardFocusPropertyId,
        UIA_IsOffscreenPropertyId,
        UIA_BoundingRectanglePropertyId,
        UIA_WindowIsModalPropertyId,
    ] {
        let _ = cache_req.AddProperty(*prop);
    }
    if collect_runtime_ids {
        let _ = cache_req.AddProperty(UIA_RuntimeIdPropertyId);
    }
    let _ = cache_req.SetTreeScope(TreeScope_Element);
    if let Ok(ctrl_cond) = automation.ControlViewCondition() {
        let _ = cache_req.SetTreeFilter(&ctrl_cond);
    }
    Ok(cache_req)
}

unsafe fn walk_tree_initialized(
    hwnd: u64,
    query: Option<&str>,
    max_elements: usize,
    max_depth: usize,
    collect_runtime_ids: bool,
    mut progress: Option<&mut dyn FnMut(UiaNode, String)>,
) -> UiaTreeResult {
    let automation: IUIAutomation = match create_uia_automation() {
        Ok(a) => a,
        Err(e) => {
            return UiaTreeResult {
                tree_markdown: format!("UIA init failed: {e}"),
                nodes: Vec::new(),
                backend: UiaBackend::Uia,
                complete: false,
                truncated: false,
                incomplete_notes: vec!["uia_initialization_failed".into()],
            }
        }
    };

    let cache_req: IUIAutomationCacheRequest =
        match build_cache_request(&automation, collect_runtime_ids) {
            Ok(r) => r,
            Err(e) => {
                return UiaTreeResult {
                    tree_markdown: format!("CreateCacheRequest failed: {e}"),
                    nodes: Vec::new(),
                    backend: UiaBackend::Uia,
                    complete: false,
                    truncated: false,
                    incomplete_notes: vec!["uia_cache_request_failed".into()],
                }
            }
        };

    let hwnd_win = windows::Win32::Foundation::HWND(hwnd as *mut _);

    // SAL (LibreOffice / OpenOffice) fallback: ALL SAL-class windows go
    // through the MSAA walker.
    //
    // Two reasons:
    //   1. **Hang avoidance** for SALSUBFRAME / SALMENU / SALTMPSUBFRAME —
    //      VCL's UIA provider hangs on `BuildUpdatedCache(TreeScope.Subtree)`
    //      under the daemon's MTA pool, wasting the outer timeout.
    //   2. **Role fidelity** for SALFRAME (main document window, Recovery
    //      dialog) — UIA technically walks fine, but the built-in
    //      MSAA→UIA proxy collapses `ROLE_SYSTEM_BUTTONDROPDOWN` (0x38) to
    //      a featureless `SplitButton` with no separable dropdown
    //      affordance. MSAA via oleacc.dll preserves the role, letting
    //      the click tool route `action:"expand"` to a right-edge
    //      SendInput click that opens the dropdown half (e.g. LO Writer
    //      "Font Color" → SALTMPSUBFRAME color picker).
    //
    // The UIA pattern dispatches we lose for SALFRAME (Toggle / Select /
    // ExpandCollapse) only matter for WinUI3 controls, which VCL doesn't
    // host. Net win.
    let sal_class: bool = {
        use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd_win, &mut buf);
        n > 0 && String::from_utf16_lossy(&buf[..n as usize]).starts_with("SAL")
    };
    if sal_class {
        return crate::msaa::walk_msaa_tree(hwnd);
    }

    // Resolve and cache the root in a single COM round-trip, with bounded
    // fallback to:
    //   1. `ElementFromHandle` + one retry with the full cache request;
    //   2. a lightweight window-property cache request (no pattern queries) so
    //      Qt/Win32 modal dialogs that reject or stall pattern queries on the
    //      root HWND can still be walked;
    //   3. bounded MSAA (`oleacc.dll`) fallback when UIA root resolution fails
    //      outright, so modal dialogs return actionable elements instead of an
    //      empty tree.
    let lightweight_root_cache =
        build_lightweight_root_cache_request(&automation, collect_runtime_ids).ok();
    let root_cached = match automation.ElementFromHandleBuildCache(hwnd_win, &cache_req) {
        Ok(e) => e,
        Err(_) => {
            let resolved = match automation.ElementFromHandle(hwnd_win) {
                Ok(uncached) => refresh_root_element(
                    &uncached,
                    &cache_req,
                    lightweight_root_cache.as_ref(),
                ),
                Err(e) => Err(e),
            };
            match resolved {
                Ok(cached) => cached,
                Err(e) => {
                    let mut msaa = crate::msaa::walk_msaa_tree_bounded(
                        hwnd,
                        Duration::from_secs(3),
                    );
                    if !msaa.nodes.is_empty() {
                        if let Some(q) = query {
                            msaa.tree_markdown = filter_tree(&msaa.tree_markdown, q);
                        }
                        msaa.incomplete_notes
                            .insert(0, "uia_root_fallback_msaa".into());
                        return msaa;
                    }
                    return UiaTreeResult {
                        tree_markdown: format!("ElementFromHandle failed: {e}"),
                        nodes: Vec::new(),
                        backend: UiaBackend::Uia,
                        complete: false,
                        truncated: false,
                        incomplete_notes: vec!["uia_target_resolution_failed".into()],
                    };
                }
            }
        }
    };
    let walker = match automation.ControlViewWalker() {
        Ok(walker) => walker,
        Err(e) => {
            return UiaTreeResult {
                tree_markdown: format!("ControlViewWalker failed: {e}"),
                nodes: Vec::new(),
                backend: UiaBackend::Uia,
                complete: false,
                truncated: false,
                incomplete_notes: vec!["uia_tree_walker_failed".into()],
            }
        }
    };

    let mut nodes: Vec<UiaNode> = Vec::new();
    let mut counter = 0usize;
    let mut total = 0usize;
    let mut status = WalkStatus::complete();
    let mut budget = ObservationWalkBudget::default();

    walk_incremental_bounded(
        &root_cached,
        &walker,
        &cache_req,
        0,
        0,
        None,
        false,
        collect_runtime_ids,
        &mut nodes,
        &mut counter,
        &mut total,
        max_elements,
        max_depth,
        &mut budget,
        &mut status,
        &mut progress,
    );

    // Fallback for CoreWindow-class apps (Calculator, Settings, older UWPs).
    // `ElementFromHandle(hwnd)` on a `Windows.UI.Core.CoreWindow` HWND returns
    // an empty wrapper — the actual XAML tree is registered at the desktop
    // root as a separate UIA element with the same ProcessId, not as a child
    // of the hwnd's UIA element. inspect.exe walks from root for these apps;
    // we mirror that here when the primary path yields nothing actionable.
    //
    // Trigger: walk produced zero actionable nodes (the primary path may have
    // still pushed a wrapper-only node — that's why we filter on
    // `element_index.is_some()`).
    //
    // Stage the fallback walk into fresh accumulators and only swap them in
    // if the fallback actually finds actionable elements. Otherwise the
    // wrapper-only node from the primary walk stays the result — better than
    // erasing it AND leaving the consumed `MAX_TOTAL_ELEMENTS` budget intact
    // for the fallback (which would then truncate large trees prematurely).
    if nodes.iter().filter(|n| n.element_index.is_some()).count() == 0 && !budget.exhausted {
        // SAL targets use the MSAA path above. Keep this guard as a strict
        // defense against ever re-entering their known-hanging UIA provider.
        let is_sal = {
            use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
            let mut buf = [0u16; 64];
            let n = GetClassNameW(hwnd_win, &mut buf);
            n > 0 && {
                let class = String::from_utf16_lossy(&buf[..n as usize]);
                class.starts_with("SAL")
            }
        };
        if !is_sal {
            if let Some(target_pid) = pid_from_hwnd(hwnd_win) {
                let mut fallback_nodes: Vec<UiaNode> = Vec::new();
                let mut fallback_counter = 0usize;
                let mut fallback_total = 0usize;
                let mut fallback_status = WalkStatus::complete();

                tracing::debug!(
                    target: "uia",
                    "ElementFromHandle returned empty tree for hwnd 0x{hwnd:x}; \
                     falling back to GetRootElement + filter ProcessId={target_pid}"
                );
                walk_root_by_pid(
                    &automation,
                    &cache_req,
                    &walker,
                    target_pid,
                    collect_runtime_ids,
                    &mut fallback_nodes,
                    &mut fallback_counter,
                    &mut fallback_total,
                    max_elements,
                    max_depth,
                    &mut budget,
                    &mut fallback_status,
                    &mut progress,
                );

                if fallback_nodes.iter().any(|n| n.element_index.is_some()) {
                    release_walk_nodes(nodes);
                    nodes = fallback_nodes;
                    status = fallback_status;
                } else {
                    release_walk_nodes(fallback_nodes);
                }
            }
            // If both UIA ElementFromHandle and desktop-root PID walk produced
            // zero actionable elements (e.g. Qt/Win32 modal dialogs whose UIA
            // child enumeration failed), try a bounded MSAA walk before giving
            // up with an empty tree.
            if nodes.iter().all(|n| n.element_index.is_none()) && !budget.exhausted {
                let msaa_budget = budget.remaining().min(Duration::from_secs(3));
                if !msaa_budget.is_zero() {
                    let mut msaa = crate::msaa::walk_msaa_tree_bounded(hwnd, msaa_budget);
                    if msaa.nodes.iter().any(|n| n.element_index.is_some()) {
                        release_walk_nodes(nodes);
                        if let Some(q) = query {
                            msaa.tree_markdown = filter_tree(&msaa.tree_markdown, q);
                        }
                        msaa.incomplete_notes
                            .insert(0, "uia_empty_fallback_msaa".into());
                        return msaa;
                    }
                    settle_node_bindings(&mut msaa.nodes, UiaBackend::Msaa, false);
                }
            }
        } else {
            release_walk_nodes(nodes);
            tracing::debug!(
                target: "uia",
                "SAL target hwnd 0x{hwnd:x} returned empty primary tree; \
                 skipping walk_root_by_pid fallback (known hanging provider). \
                 Caller should use press_key/screenshot fallbacks per the get_window_state diagnostic."
            );
            let stub = format!(
                "- Window <SAL class — empty primary UIA tree>\n\
                 (SAL providers don't expose modal-dialog children via \
                 ElementFromHandle, and the desktop-root fallback walk that \
                 would normally find them is known to hang. Use one of: \
                 (a) pixel `click(x, y)` off the screenshot `get_window_state` \
                 returns alongside this tree; \
                 (b) `press_key` with `delivery_mode:\"foreground\"` (Esc / Enter / Y / N).)\n"
            );
            return UiaTreeResult {
                tree_markdown: stub,
                nodes: Vec::new(),
                backend: UiaBackend::Uia,
                complete: false,
                truncated: false,
                incomplete_notes: vec!["uia_sal_primary_tree_empty".into()],
            };
        }
    }

    // Project and prune collected nodes (collapsing layout wrapper chains,
    // deduplicating redundant Text children, assigning contiguous top-down
    // element_index values), while releasing COM references for pruned nodes.
    // All surviving element_ptr and element_index bindings remain intact even
    // when the 5-second cooperative walk budget expires!
    let (nodes, dropped) = projection::project_nodes_with_dropped(nodes);
    release_walk_nodes(dropped);

    let lines: Vec<(usize, String)> = nodes
        .iter()
        .map(|node| (node.depth, format_node_line(node)))
        .collect();
    let raw_md = render_lines(&lines);
    let mut tree_markdown = if let Some(q) = query {
        filter_tree(&raw_md, q)
    } else {
        raw_md
    };
    if budget.exhausted {
        tree_markdown.push_str(
            "\n⚠️  UIA tree truncated by the 5-second observation time budget. \
             Listed elements remain valid; missing elements were not observed.",
        );
    }

    UiaTreeResult {
        tree_markdown,
        nodes,
        backend: UiaBackend::Uia,
        complete: status.complete,
        truncated: status.truncated,
        incomplete_notes: status.incomplete_notes,
    }
}

/// Resolve the owning process id of `hwnd` via `GetWindowThreadProcessId`.
/// Returns `None` if the API fails or the HWND is invalid.
unsafe fn pid_from_hwnd(hwnd: windows::Win32::Foundation::HWND) -> Option<u32> {
    use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
    let mut pid: u32 = 0;
    let tid = GetWindowThreadProcessId(hwnd, Some(&mut pid));
    if tid == 0 || pid == 0 {
        None
    } else {
        Some(pid)
    }
}

/// Root-walk UIA fallback for apps whose top-level window is a
/// `Windows.UI.Core.CoreWindow` (Calculator, Settings, older UWPs).
///
/// `ElementFromHandle(CoreWindow_hwnd)` returns an empty wrapper for these —
/// the actual XAML tree is registered at the desktop root as a sibling
/// element with the same `ProcessId`. We enumerate the root's children
/// (filtered by `ProcessId == target_pid`) and walk descendants from there,
/// reusing the caller's `cache_req` so the same properties + patterns get
/// pre-fetched as the primary path.
#[allow(clippy::too_many_arguments)]
unsafe fn walk_root_by_pid(
    automation: &IUIAutomation,
    cache_req: &IUIAutomationCacheRequest,
    walker: &IUIAutomationTreeWalker,
    target_pid: u32,
    collect_runtime_ids: bool,
    nodes: &mut Vec<UiaNode>,
    counter: &mut usize,
    total: &mut usize,
    max_elements: usize,
    max_depth: usize,
    budget: &mut ObservationWalkBudget,
    status: &mut WalkStatus,
    progress: &mut Option<&mut dyn FnMut(UiaNode, String)>,
) {
    let root = match automation.GetRootElement() {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(target: "uia", "GetRootElement failed: {e}");
            status.incomplete("uia_root_resolution_failed");
            return;
        }
    };
    let pid_cache_req = match automation.CreateCacheRequest() {
        Ok(req) => {
            let _ = req.AddProperty(UIA_ProcessIdPropertyId);
            let _ = req.SetTreeScope(TreeScope_Element);
            if let Ok(ctrl_cond) = automation.ControlViewCondition() {
                let _ = req.SetTreeFilter(&ctrl_cond);
            }
            req
        }
        Err(_) => cache_req.clone(),
    };
    let mut elem = match walker.GetFirstChildElementBuildCache(&root, &pid_cache_req) {
        Ok(element) => Some(element),
        Err(error) if is_empty_cached_leaf(&error) => None,
        Err(error) => {
            tracing::debug!(target: "uia", "root first child failed: {error}");
            status.incomplete("uia_root_children_failed");
            return;
        }
    };
    // Desktop root discovery is separate from the caller's target-subtree
    // budget, but it is still bounded so a broken desktop provider cannot
    // make an unbounded number of cross-process calls.
    for _ in 0..512 {
        if !budget.admit() {
            status.truncate("uia_walk_budget_exceeded");
            break;
        }
        let Some(current) = elem.take() else { break };
        let pid: u32 = match current.GetCachedPropertyValue(UIA_ProcessIdPropertyId) {
            Ok(v) => {
                let raw = v.as_raw();
                if raw.Anonymous.Anonymous.vt != 3 {
                    elem = next_sibling_cached(walker, &current, &pid_cache_req, status);
                    continue;
                }
                raw.Anonymous.Anonymous.Anonymous.lVal as u32
            }
            Err(_) => {
                status.incomplete("uia_root_process_id_failed");
                elem = next_sibling_cached(walker, &current, &pid_cache_req, status);
                continue;
            }
        };
        if pid != target_pid {
            elem = next_sibling_cached(walker, &current, &pid_cache_req, status);
            continue;
        }
        let cached_target = match refresh_element(&current, cache_req) {
            Ok(cached) => cached,
            Err(error) => {
                tracing::debug!(target: "uia", "root fallback cache refresh failed: {error}");
                status.incomplete("uia_provider_invalidated");
                elem = next_sibling_cached(walker, &current, &pid_cache_req, status);
                continue;
            }
        };
        walk_incremental_bounded(
            &cached_target,
            walker,
            cache_req,
            0,
            0,
            None,
            false,
            collect_runtime_ids,
            nodes,
            counter,
            total,
            max_elements,
            max_depth,
            budget,
            status,
            progress,
        );
        elem = next_sibling_cached(walker, &current, &pid_cache_req, status);
    }
}

unsafe fn next_sibling_cached(
    walker: &IUIAutomationTreeWalker,
    element: &IUIAutomationElement,
    cache_req: &IUIAutomationCacheRequest,
    status: &mut WalkStatus,
) -> Option<IUIAutomationElement> {
    match walker.GetNextSiblingElementBuildCache(element, cache_req) {
        Ok(element) => Some(element),
        Err(error) if is_empty_cached_leaf(&error) => None,
        Err(_) => {
            status.incomplete("uia_sibling_read_failed");
            None
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn walk_incremental_bounded(
    element: &IUIAutomationElement,
    walker: &IUIAutomationTreeWalker,
    cache_req: &IUIAutomationCacheRequest,
    depth: usize,
    raw_depth: usize,
    parent_index: Option<usize>,
    in_web_content: bool,
    collect_runtime_ids: bool,
    nodes: &mut Vec<UiaNode>,
    counter: &mut usize,
    total: &mut usize,
    max_elements: usize,
    max_depth: usize,
    budget: &mut ObservationWalkBudget,
    status: &mut WalkStatus,
    progress: &mut Option<&mut dyn FnMut(UiaNode, String)>,
) {
    // Cooperative 5-second wall-clock guard and element/depth bounds run before
    // descending into children so a slow provider never stalls indefinitely and
    // already-collected bindings stay valid.
    if !budget.admit() {
        status.truncate("uia_walk_budget_exceeded");
        return;
    }
    let max_raw_depth = max_depth.saturating_mul(6).max(150);
    if depth > max_depth || raw_depth > max_raw_depth {
        status.truncate("uia_max_depth_reached");
        return;
    }
    if *total >= max_elements {
        status.truncate("uia_max_elements_reached");
        return;
    }
    *total += 1;

    // All reads below come from the pre-populated element cache (zero extra COM RPCs).
    let control_type = read_cached_control_type(element);
    let name = read_cached_bstr_name(element);
    let raw_value = read_cached_bstr_value(element);
    let automation_id = read_cached_bstr(element, UIA_AutomationIdPropertyId);
    let raw_help_text = read_cached_bstr(element, UIA_HelpTextPropertyId);
    let full_description = read_cached_bstr(element, UIA_FullDescriptionPropertyId);
    // Keep `help_text` populated when only `FullDescription` is set so downstream
    // callers reading `node.help_text` (e.g. structured label fallback) benefit too.
    let help_text = raw_help_text.or_else(|| full_description.clone());
    let aria_role = read_cached_bstr(element, UIA_AriaRolePropertyId);
    let enabled = read_cached_bool(element, UIA_IsEnabledPropertyId);
    let focused = read_cached_bool(element, UIA_HasKeyboardFocusPropertyId);
    // Missing UIA state must remain unknown on the structured observation
    // surface. Action discovery keeps its historical best-effort assumption.
    let is_enabled = enabled.unwrap_or(true);
    let selected = read_cached_selected(element);
    let expanded = read_cached_expanded(element);
    let (range_val, min_value, max_value) = read_cached_range(element);
    let value = raw_value.or_else(|| range_val.map(format_range_number));
    let modal = if control_type == "Window" {
        match element.GetCachedPropertyValueEx(UIA_WindowIsModalPropertyId, true) {
            Ok(value) if value.as_raw().Anonymous.Anonymous.vt == 11 => {
                Some(value.as_raw().Anonymous.Anonymous.Anonymous.boolVal != 0)
            }
            Ok(_) => None,
            Err(_) => {
                status.incomplete("uia_modal_read_failed");
                None
            }
        }
    } else {
        None
    };

    let actions = detect_cached_actions(element, &control_type, is_enabled);
    let is_actionable = !actions.is_empty() && is_enabled;
    let is_disabled_interactive =
        enabled == Some(false) && projection::is_interactive_control_type(&control_type);
    let has_range = min_value.is_some() && max_value.is_some();

    let collapsible_wrapper = projection::is_collapsible_walk_wrapper(
        &control_type,
        name.as_deref(),
        value.as_deref(),
        help_text.as_deref(),
        full_description.as_deref(),
        automation_id.as_deref(),
        aria_role.as_deref(),
        enabled,
        focused,
        selected,
        expanded,
        has_range,
        &actions,
    );

    let has_content = name
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || value.as_deref().is_some_and(|s| !s.trim().is_empty())
        || help_text.as_deref().is_some_and(|s| !s.trim().is_empty())
        || full_description
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        || automation_id
            .as_deref()
            .is_some_and(projection::is_semantic_automation_id)
        || aria_role
            .as_deref()
            .is_some_and(|role| projection::is_meaningful_aria_role(&control_type, role))
        || focused == Some(true)
        || selected == Some(true)
        || expanded.is_some()
        || has_range
        || is_disabled_interactive
        || projection::is_context_container(&control_type);

    let mut emitted_parent: Option<usize> = parent_index;
    let emitted = !collapsible_wrapper && (is_actionable || has_content);
    if emitted {
        let retained: IUIAutomationElement = element.clone();
        let ptr = retained.as_raw() as usize;
        std::mem::forget(retained);

        let runtime_id = if collect_runtime_ids {
            read_cached_runtime_id(element)
        } else {
            None
        };

        // Bounding rect is already cached in `cache_req` (0 extra COM RPCs); capture
        // it for every emitted node so promoted interactive wrappers/text remain clickable.
        let (center_x, center_y, rect) = read_cached_bounding_rect_full(element);
        let (element_index, node_actions) = if is_actionable {
            let idx = *counter;
            *counter += 1;
            emitted_parent = Some(idx);
            (Some(idx), actions)
        } else {
            (None, Vec::new())
        };

        let node = UiaNode {
            element_index,
            control_type: control_type.clone(),
            name,
            value,
            automation_id,
            help_text,
            actions: node_actions,
            runtime_id,
            enabled,
            selected,
            modal,
            element_ptr: ptr,
            center_x,
            center_y,
            rect,
            msaa_role: None,
            depth,
            parent_element_index: parent_index,
            in_web_content,
            focused,
            full_description,
            aria_role,
            expanded,
            min_value,
            max_value,
        };

        if let Some(callback) = progress.as_deref_mut() {
            let line = format_node_line(&node);
            let mut detached = node.clone();
            detached.element_ptr = 0;
            callback(detached, line);
        }
        nodes.push(node);
    }

    // Unnamed/empty layout wrappers do not consume a semantic depth level so
    // deeply nested Electron/Chromium DOMs do not hit DEFAULT_MAX_DEPTH early.
    let child_depth = if emitted { depth + 1 } else { depth };
    let child_raw_depth = raw_depth + 1;
    if child_depth > max_depth || child_raw_depth > max_raw_depth {
        status.truncate("uia_max_depth_reached");
        return;
    }
    if *total >= max_elements {
        status.truncate("uia_max_elements_reached");
        return;
    }
    if !budget.admit() {
        status.truncate("uia_walk_budget_exceeded");
        return;
    }

    // Fetch first child AND populate its cache in a single COM RPC.
    let mut child = match walker.GetFirstChildElementBuildCache(element, cache_req) {
        Ok(child) => Some(child),
        Err(error) if is_empty_cached_leaf(&error) => None,
        Err(_) => {
            status.incomplete("uia_children_read_failed");
            None
        }
    };
    let child_in_web_content = in_web_content || control_type.eq_ignore_ascii_case("Document");
    while let Some(current) = child.take() {
        if !budget.admit() {
            status.truncate("uia_walk_budget_exceeded");
            break;
        }
        if *total >= max_elements {
            status.truncate("uia_max_elements_reached");
            break;
        }
        walk_incremental_bounded(
            &current,
            walker,
            cache_req,
            child_depth,
            child_raw_depth,
            emitted_parent,
            child_in_web_content,
            collect_runtime_ids,
            nodes,
            counter,
            total,
            max_elements,
            max_depth,
            budget,
            status,
            progress,
        );
        if !budget.admit() {
            status.truncate("uia_walk_budget_exceeded");
            break;
        }
        if *total >= max_elements {
            status.truncate("uia_max_elements_reached");
            break;
        }
        // Fetch next sibling AND populate its cache in a single COM RPC.
        child = next_sibling_cached(walker, &current, cache_req, status);
    }
}

unsafe fn refresh_root_element(
    element: &IUIAutomationElement,
    full_cache_req: &IUIAutomationCacheRequest,
    lightweight_cache_req: Option<&IUIAutomationCacheRequest>,
) -> windows::core::Result<IUIAutomationElement> {
    std::thread::sleep(std::time::Duration::from_millis(40));
    match element.BuildUpdatedCache(full_cache_req) {
        Ok(cached) => Ok(cached),
        Err(full_err) => match lightweight_cache_req {
            Some(light_req) => element.BuildUpdatedCache(light_req).or(Err(full_err)),
            None => Err(full_err),
        },
    }
}

unsafe fn refresh_element(
    element: &IUIAutomationElement,
    cache_req: &IUIAutomationCacheRequest,
) -> windows::core::Result<IUIAutomationElement> {
    const MAX_ATTEMPTS: usize = 3;
    let mut last = None;
    for attempt in 0..MAX_ATTEMPTS {
        match element.BuildUpdatedCache(cache_req) {
            Ok(cached) => return Ok(cached),
            Err(error) => {
                last = Some(error);
                if attempt + 1 != MAX_ATTEMPTS {
                    std::thread::sleep(std::time::Duration::from_millis(40));
                }
            }
        }
    }
    Err(last.expect("cache refresh attempted"))
}

fn is_empty_cached_leaf(error: &windows::core::Error) -> bool {
    error.code() == S_OK
}

#[cfg(test)]
mod cached_children_tests {
    use super::*;

    #[test]
    fn null_cached_children_are_an_empty_leaf() {
        assert!(is_empty_cached_leaf(&windows::core::Error::empty()));
        assert!(!is_empty_cached_leaf(&windows::core::Error::from_hresult(
            windows::core::HRESULT(0x80004005_u32 as i32),
        )));
    }

    #[test]
    fn observation_walk_budget_admits_until_elapsed_then_stays_exhausted() {
        let mut budget = ObservationWalkBudget::default();
        assert!(budget.admit());
        assert!(!budget.exhausted);

        budget.started = Some(Instant::now() - OBSERVATION_WALK_BUDGET);
        assert!(!budget.admit());
        assert!(budget.exhausted);
        assert!(budget.remaining().is_zero());
        // Once exhausted, subsequent checks stay false.
        assert!(!budget.admit());
    }
}

fn read_cached_control_type(element: &IUIAutomationElement) -> String {
    unsafe {
        element
            .CachedControlType()
            .ok()
            .map(|ct| control_type_name(ct.0))
            .unwrap_or_else(|| "Unknown".into())
    }
}

fn read_cached_bstr_name(element: &IUIAutomationElement) -> Option<String> {
    unsafe {
        let bstr = element.CachedName().ok()?;
        let s = bstr.to_string();
        if s.trim().is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

fn read_cached_bstr_value(element: &IUIAutomationElement) -> Option<String> {
    read_cached_bstr(element, UIA_ValueValuePropertyId)
}

fn read_cached_bstr(
    element: &IUIAutomationElement,
    property_id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<String> {
    unsafe {
        let variant = element.GetCachedPropertyValue(property_id).ok()?;
        if variant.as_raw().Anonymous.Anonymous.vt == 8 {
            let bstr = BSTR::from_raw(variant.as_raw().Anonymous.Anonymous.Anonymous.bstrVal);
            let s = bstr.to_string();
            std::mem::forget(bstr);
            if s.trim().is_empty() {
                None
            } else {
                Some(s)
            }
        } else {
            None
        }
    }
}

fn read_cached_bool(
    element: &IUIAutomationElement,
    property_id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<bool> {
    unsafe {
        let variant = element.GetCachedPropertyValue(property_id).ok()?;
        if variant.as_raw().Anonymous.Anonymous.vt == 11 {
            Some(variant.as_raw().Anonymous.Anonymous.Anonymous.boolVal != 0)
        } else {
            None
        }
    }
}

/// Read bounding rect as (center_x, center_y, Some((l,t,r,b))). Returns
/// rect=None when the element has no meaningful BoundingRectangle (offscreen
/// containers, structure-only elements).
fn read_cached_bounding_rect_full(
    element: &IUIAutomationElement,
) -> (i32, i32, Option<(i32, i32, i32, i32)>) {
    unsafe {
        match element.CachedBoundingRectangle() {
            Ok(r) if r.right > r.left && r.bottom > r.top => (
                (r.left + r.right) / 2,
                (r.top + r.bottom) / 2,
                Some((r.left, r.top, r.right, r.bottom)),
            ),
            _ => (0, 0, None),
        }
    }
}

fn detect_cached_actions(
    element: &IUIAutomationElement,
    control_type: &str,
    is_enabled: bool,
) -> Vec<String> {
    if !is_enabled {
        return vec![];
    }
    let mut actions = Vec::new();
    unsafe {
        if element.GetCachedPattern(UIA_InvokePatternId).is_ok() {
            actions.push("invoke".into());
        }
        if element.GetCachedPattern(UIA_TogglePatternId).is_ok() {
            actions.push("toggle".into());
        }
        if element.GetCachedPattern(UIA_SelectionItemPatternId).is_ok() {
            actions.push("select".into());
        }
        if element
            .GetCachedPattern(UIA_ExpandCollapsePatternId)
            .is_ok()
        {
            actions.push("expand".into());
        }
        let mut has_set_value = false;
        if element.GetCachedPattern(UIA_ValuePatternId).is_ok()
            && read_cached_bool(element, UIA_ValueIsReadOnlyPropertyId) == Some(false)
        {
            actions.push("set_value".into());
            has_set_value = true;
        }
        // RangeValuePattern is exposed by Sliders, ProgressBars, and other
        // numeric-range controls. Without this entry the slider parent
        // gets actions=[] → marked non-actionable → no `[N]` index in the
        // flat tree, making the slider unaddressable by AutomationId.
        if !has_set_value
            && element.GetCachedPattern(UIA_RangeValuePatternId).is_ok()
            && read_cached_bool(element, UIA_RangeValueIsReadOnlyPropertyId) == Some(false)
        {
            actions.push("set_value".into());
            has_set_value = true;
        }
        // TextPattern alone on static/container controls (Document, Group, Pane,
        // Text, Custom, List, Table, etc.) is read-only text selection and MUST
        // NOT mark them actionable. Only treat TextPattern as an action surface
        // on editable Edit controls that did not already advertise set_value.
        if !has_set_value
            && control_type == "Edit"
            && element.GetCachedPattern(UIA_TextPatternId).is_ok()
            && read_cached_bool(element, UIA_ValueIsReadOnlyPropertyId) != Some(true)
        {
            actions.push("text".into());
        }
        if element.GetCachedPattern(UIA_ScrollPatternId).is_ok() {
            actions.push("scroll".into());
        }
    }
    if actions.is_empty() && control_type == "MenuItem" {
        // Some WPF MenuItem peers show up in ControlView with a usable name
        // and bounding rectangle, but without cached Invoke/ExpandCollapse
        // patterns. Index them anyway so click can retry live patterns and then
        // fall back to the coordinate injector if UIA still reports no pattern.
        actions.push("invoke".into());
    }
    actions
}

fn read_cached_selected(element: &IUIAutomationElement) -> Option<bool> {
    unsafe {
        if let Ok(pattern) = element.GetCachedPattern(UIA_TogglePatternId) {
            if let Ok(toggle) = pattern.cast::<IUIAutomationTogglePattern>() {
                return match toggle.CachedToggleState() {
                    Ok(state) if state == ToggleState_On => Some(true),
                    Ok(state) if state == ToggleState_Off => Some(false),
                    _ => None,
                };
            }
        }
        if let Ok(pattern) = element.GetCachedPattern(UIA_SelectionItemPatternId) {
            if let Ok(selection) = pattern.cast::<IUIAutomationSelectionItemPattern>() {
                return selection
                    .CachedIsSelected()
                    .ok()
                    .map(|selected| selected.as_bool());
            }
        }
    }
    None
}

fn read_cached_expanded(element: &IUIAutomationElement) -> Option<bool> {
    unsafe {
        if let Ok(pattern) = element.GetCachedPattern(UIA_ExpandCollapsePatternId) {
            if let Ok(ec) = pattern.cast::<IUIAutomationExpandCollapsePattern>() {
                return match ec.CachedExpandCollapseState() {
                    Ok(state)
                        if state == ExpandCollapseState_Expanded
                            || state == ExpandCollapseState_PartiallyExpanded =>
                    {
                        Some(true)
                    }
                    Ok(state) if state == ExpandCollapseState_Collapsed => Some(false),
                    _ => None,
                };
            }
        }
    }
    None
}

fn read_cached_f64(
    element: &IUIAutomationElement,
    property_id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<f64> {
    unsafe {
        let variant = element.GetCachedPropertyValueEx(property_id, true).ok()?;
        let raw = variant.as_raw();
        if raw.Anonymous.Anonymous.vt == 5 {
            // VT_R8
            let val = raw.Anonymous.Anonymous.Anonymous.dblVal;
            val.is_finite().then_some(val)
        } else {
            None
        }
    }
}

fn read_cached_range(element: &IUIAutomationElement) -> (Option<f64>, Option<f64>, Option<f64>) {
    unsafe {
        if element.GetCachedPattern(UIA_RangeValuePatternId).is_err() {
            return (None, None, None);
        }
    }
    (
        read_cached_f64(element, UIA_RangeValueValuePropertyId),
        read_cached_f64(element, UIA_RangeValueMinimumPropertyId),
        read_cached_f64(element, UIA_RangeValueMaximumPropertyId),
    )
}

fn format_range_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

fn read_cached_runtime_id(element: &IUIAutomationElement) -> Option<Vec<i32>> {
    unsafe {
        use windows::Win32::System::Ole::{
            SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
        };

        // VT_ARRAY (0x2000) | VT_I4 (3) = 0x2003
        const VT_ARRAY_I4: u16 = 0x2000 | 3;
        let variant = element
            .GetCachedPropertyValue(UIA_RuntimeIdPropertyId)
            .ok()?;
        let raw = variant.as_raw();
        if raw.Anonymous.Anonymous.vt != VT_ARRAY_I4 {
            return None;
        }
        let array = raw.Anonymous.Anonymous.Anonymous.parray
            as *const windows::Win32::System::Com::SAFEARRAY;
        if array.is_null() || SafeArrayGetDim(array) != 1 {
            return None;
        }
        let lower = SafeArrayGetLBound(array, 1).ok()?;
        let upper = SafeArrayGetUBound(array, 1).ok()?;
        if upper < lower {
            return None;
        }
        let mut values = Vec::with_capacity((upper - lower + 1) as usize);
        for index in lower..=upper {
            let mut value = 0i32;
            SafeArrayGetElement(
                array,
                &index,
                &mut value as *mut i32 as *mut core::ffi::c_void,
            )
            .ok()?;
            values.push(value);
        }
        // Do NOT call SafeArrayDestroy: `variant` owns `parray` and releases it on Drop.
        (!values.is_empty()).then_some(values)
    }
}

pub(crate) fn control_type_name(id: i32) -> String {
    match id {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        50039 => "SemanticZoom",
        50040 => "AppBar",
        _ => "Unknown",
    }
    .into()
}

pub(crate) fn format_node_line(node: &UiaNode) -> String {
    let body = projection::format_app_body(node);
    match node.element_index {
        Some(idx) => format!("- [{idx}] {body}"),
        None => format!("- {body}"),
    }
}

pub(crate) fn format_revision_body(node: &UiaNode) -> String {
    let label = node
        .name
        .as_deref()
        .or(node.value.as_deref())
        .or(node.automation_id.as_deref())
        .or(node.help_text.as_deref())
        .unwrap_or_default();
    let mut fields = vec![
        format!("<{}>", node.control_type),
        serde_json::to_string(label).expect("string labels serialize"),
    ];
    if let Some(value) = node.value.as_deref().filter(|value| !value.is_empty()) {
        fields.push(format!(
            "value={}",
            serde_json::to_string(value).expect("string values serialize")
        ));
    }
    if let Some(automation_id) = node
        .automation_id
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        fields.push(format!(
            "automation_id={}",
            serde_json::to_string(automation_id).expect("string ids serialize")
        ));
    }
    if let Some(enabled) = node.enabled {
        fields.push(format!("enabled={enabled}"));
    }
    if node.focused == Some(true) {
        fields.push("focused=true".into());
    }
    if let Some(expanded) = node.expanded {
        fields.push(format!("expanded={expanded}"));
    }
    if let Some(selected) = node.selected {
        fields.push(format!("selected={selected}"));
    }
    if !node.actions.is_empty() {
        fields.push(format!(
            "actions={}",
            serde_json::to_string(&node.actions).expect("string actions serialize")
        ));
    }
    if let Some((left, top, right, bottom)) = node.rect {
        fields.push(format!(
            "frame={left},{top},{},{}",
            (right - left).max(0),
            (bottom - top).max(0)
        ));
    }
    if node.in_web_content {
        fields.push("in_web_content=true".into());
    }
    fields.join(" ")
}

pub(crate) fn format_app_revision_body(node: &UiaNode) -> String {
    projection::format_app_body(node)
}

fn render_lines(lines: &[(usize, String)]) -> String {
    let mut out = String::new();
    for (depth, line) in lines {
        for _ in 0..*depth {
            out.push_str("  ");
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

fn filter_tree(markdown: &str, query: &str) -> String {
    let needle = query.to_lowercase();
    let lines: Vec<&str> = markdown.lines().collect();
    let mut ancestors: Vec<&str> = Vec::new();
    let mut last_emitted: Vec<Option<&str>> = Vec::new();
    let mut output: Vec<&str> = Vec::new();

    for line in &lines {
        let depth = line.chars().take_while(|c| *c == ' ').count() / 2;
        while ancestors.len() <= depth {
            ancestors.push("");
            last_emitted.push(None);
        }
        for d in (depth + 1)..ancestors.len() {
            last_emitted[d] = None;
        }
        ancestors[depth] = line;

        if line.to_lowercase().contains(&needle) {
            for d in 0..depth {
                if ancestors[d].is_empty() {
                    continue;
                }
                if last_emitted[d] == Some(ancestors[d]) {
                    continue;
                }
                last_emitted[d] = Some(ancestors[d]);
                output.push(ancestors[d]);
            }
            last_emitted[depth] = Some(line);
            output.push(line);
        }
    }

    if output.is_empty() {
        return String::new();
    }
    let mut r = output.join("\n");
    r.push('\n');
    r
}
