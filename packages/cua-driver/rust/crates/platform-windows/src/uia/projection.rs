//! Windows UIA accessibility tree projection, pruning, and compact formatting.
//!
//! Mirrors the macOS AX projection ergonomics:
//! - Collapses unnamed/empty layout wrapper chains (`Pane`, `Group`, `Custom`, `Unknown`)
//!   so children lift up to compact indentation depth.
//! - Deduplicates redundant child `Text` nodes whose text matches their parent's label,
//!   and merges consecutive plain `Text` siblings within the same trust boundary.
//! - Keeps disabled interactive controls visible with the `disabled` flag.
//! - Reassigns contiguous top-down `element_index` (`0..k`) and remaps
//!   `parent_element_index` after projection so `ElementCache` aligns 1:1 with rendered rows.
//! - Formats compact, high-signal lines omitting boilerplate default actions while
//!   surfacing `desc="..."`, semantic `id=...`, `focused`, `expanded`/`collapsed`,
//!   `selected`/`checked`, `disabled`, and `range=min..max`.

use std::collections::HashSet;

use super::UiaNode;

struct Branch {
    node: UiaNode,
    children: Vec<Branch>,
}

/// Returns `true` if `control_type` is an interactive control whose disabled
/// state is meaningful to surface in the tree.
pub(crate) fn is_interactive_control_type(control_type: &str) -> bool {
    matches!(
        control_type,
        "Button"
            | "SplitButton"
            | "CheckBox"
            | "RadioButton"
            | "ComboBox"
            | "Edit"
            | "Hyperlink"
            | "MenuItem"
            | "TabItem"
            | "ListItem"
            | "TreeItem"
            | "DataItem"
            | "Slider"
            | "Spinner"
    )
}

/// Returns `true` if `control_type` is a structural context container that
/// provides landmark hierarchy even when unnamed.
pub(crate) fn is_context_container(control_type: &str) -> bool {
    matches!(
        control_type,
        "Window"
            | "Document"
            | "Menu"
            | "MenuBar"
            | "Table"
            | "DataGrid"
            | "Tree"
            | "List"
            | "Tab"
            | "ToolBar"
            | "StatusBar"
    )
}

/// Returns `true` if `control_type` is a generic layout wrapper that should
/// collapse when unnamed and stateless.
pub(crate) fn is_layout_wrapper_type(control_type: &str) -> bool {
    matches!(control_type, "Pane" | "Group" | "Custom" | "Unknown")
}

/// Returns `true` when `control_type` is a generic wrapper (`Custom`, `Group`,
/// `Pane`) and `aria_role` adds meaningful landmark or widget semantics.
pub(crate) fn is_meaningful_aria_role(control_type: &str, aria_role: &str) -> bool {
    if !matches!(control_type, "Custom" | "Group" | "Pane") {
        return false;
    }
    matches!(
        aria_role.trim(),
        "dialog"
            | "alertdialog"
            | "alert"
            | "navigation"
            | "search"
            | "main"
            | "banner"
            | "complementary"
            | "contentinfo"
            | "form"
            | "switch"
            | "status"
            | "heading"
            | "tablist"
            | "tabpanel"
            | "toolbar"
            | "menu"
            | "menubar"
            | "listbox"
            | "tree"
            | "grid"
            | "combobox"
    )
}

/// Returns a concise, meaningful ARIA role when the UIA control type is a
/// generic wrapper (`Custom`, `Group`, `Pane`) and the ARIA role adds real
/// landmark or widget semantics.
pub(crate) fn meaningful_aria_role(node: &UiaNode) -> Option<&str> {
    let role = node.aria_role.as_deref()?.trim();
    is_meaningful_aria_role(&node.control_type, role).then_some(role)
}

/// Returns `true` when `raw` is a concise, human-authored semantic `AutomationId`
/// (e.g. `global-search`, `product-rail`, `SearchBox`, `tab-1`) rather than a
/// generated numeric ID, UUID, hex hash, or framework auto-ID.
pub(crate) fn is_semantic_automation_id(raw: &str) -> bool {
    let id = raw.trim();
    if id.is_empty() || id.len() > 48 {
        return false;
    }
    // Reject anything with whitespace, colons (React `:r0:`, Radix `radix-:r1:`),
    // or characters outside clean identifier tokens.
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return false;
    }
    // Must contain at least one ASCII letter (filters out pure numbers like "12345" or "1.2.3").
    if !id.bytes().any(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    // Reject UUIDs (8-4-4-4-12 hex) and long hex-only strings (>= 12 hex digits).
    if is_uuid_like(id) || is_long_hex_token(id) {
        return false;
    }
    // Reject generated framework prefixes followed by digits or random tokens.
    let lower = id.to_ascii_lowercase();
    for prefix in [
        "mui-",
        "radix-",
        "headlessui-",
        "chakra-",
        "ember",
        "react-select-",
        "rc_select_",
        "el-id-",
        "ant-",
    ] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if rest.bytes().any(|b| b.is_ascii_digit()) {
                return false;
            }
        }
    }
    // Reject IDs containing a long run of digits (>= 6 consecutive digits, e.g. timestamps/hashes).
    let mut digit_run = 0usize;
    for b in id.bytes() {
        if b.is_ascii_digit() {
            digit_run += 1;
            if digit_run >= 6 {
                return false;
            }
        } else {
            digit_run = 0;
        }
    }
    // Reject long hex suffixes separated by `-` or `_` (e.g. `panel_a1b2c3d4e5f6`).
    for segment in id.split(['-', '_', '.']) {
        if segment.len() >= 10
            && segment.bytes().all(|b| b.is_ascii_hexdigit())
            && segment.bytes().any(|b| b.is_ascii_digit())
            && segment.bytes().any(|b| b.is_ascii_alphabetic())
        {
            return false;
        }
    }
    true
}

fn is_uuid_like(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() == 36
        && bytes[8] == b'-'
        && bytes[13] == b'-'
        && bytes[18] == b'-'
        && bytes[23] == b'-'
    {
        return bytes
            .iter()
            .enumerate()
            .all(|(i, &b)| matches!(i, 8 | 13 | 18 | 23) || b.is_ascii_hexdigit());
    }
    bytes.len() == 32 && bytes.iter().all(|b| b.is_ascii_hexdigit())
}

fn is_long_hex_token(s: &str) -> bool {
    s.len() >= 12
        && s.bytes().all(|b| b.is_ascii_hexdigit())
        && s.bytes().any(|b| b.is_ascii_digit())
}

pub(crate) fn semantic_automation_id(node: &UiaNode) -> Option<&str> {
    node.automation_id
        .as_deref()
        .map(str::trim)
        .filter(|id| is_semantic_automation_id(id))
}

/// Combined description from `FullDescription` and `HelpText`, deduplicated
/// against each other.
pub(crate) fn combined_description(node: &UiaNode) -> Option<String> {
    let full = node
        .full_description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let help = node
        .help_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (full, help) {
        (Some(f), Some(h)) => {
            if same_normalized_text(f, h) {
                Some(f.to_owned())
            } else if f.contains(h) {
                Some(f.to_owned())
            } else if h.contains(f) {
                Some(h.to_owned())
            } else {
                Some(format!("{f}; {h}"))
            }
        }
        (Some(f), None) => Some(f.to_owned()),
        (None, Some(h)) => Some(h.to_owned()),
        (None, None) => None,
    }
}

fn primary_label(node: &UiaNode) -> &str {
    node.name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            node.full_description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            node.help_text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            node.value
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| semantic_automation_id(node))
        .unwrap_or_default()
}

pub(crate) fn same_normalized_text(left: &str, right: &str) -> bool {
    let mut left_words = left.split_whitespace();
    let mut right_words = right.split_whitespace();
    loop {
        match (left_words.next(), right_words.next()) {
            (Some(l), Some(r)) if l == r => continue,
            (None, None) => return true,
            _ => return false,
        }
    }
}

fn has_renderable_range(node: &UiaNode) -> bool {
    let (Some(min), Some(max)) = (node.min_value, node.max_value) else {
        return false;
    };
    let binary_control = min == 0.0
        && max == 1.0
        && matches!(
            node.control_type.as_str(),
            "Button" | "SplitButton" | "CheckBox" | "RadioButton"
        );
    min.is_finite() && max.is_finite() && max > min && !binary_control
}

fn protected(node: &UiaNode) -> bool {
    node.element_index.is_some()
        || !node.actions.is_empty()
        || node.focused == Some(true)
        || node.selected == Some(true)
        || node.expanded.is_some()
}

fn distinct_description(node: &UiaNode, label: &str) -> Option<String> {
    let desc = combined_description(node)?;
    if desc.is_empty() || same_normalized_text(&desc, label) {
        return None;
    }
    if let Some(val) = node.value.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if same_normalized_text(&desc, val) {
            return None;
        }
    }
    Some(desc)
}

fn label_only(node: &UiaNode) -> bool {
    let label = primary_label(node);
    node.enabled != Some(false)
        && distinct_description(node, label).is_none()
        && semantic_automation_id(node).is_none()
        && meaningful_aria_role(node).is_none()
        && node.selected != Some(true)
        && node.focused != Some(true)
        && node.expanded.is_none()
        && !has_renderable_range(node)
        && [
            node.name.as_deref(),
            node.value.as_deref(),
            node.help_text.as_deref(),
            node.full_description.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .all(|v| same_normalized_text(v, label))
}

fn text_only(branch: &Branch) -> bool {
    branch.node.control_type == "Text"
        && branch.children.is_empty()
        && !protected(&branch.node)
        && label_only(&branch.node)
}

fn has_descriptive_content(node: &UiaNode) -> bool {
    !primary_label(node).is_empty()
        || node.value.as_deref().is_some_and(|v| !v.trim().is_empty())
        || node
            .help_text
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
        || node
            .full_description
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
        || semantic_automation_id(node).is_some()
        || meaningful_aria_role(node).is_some()
        || node.selected == Some(true)
        || node.focused == Some(true)
        || node.expanded.is_some()
        || has_renderable_range(node)
}

/// Returns `true` if a node encountered during the UIA walk is an empty,
/// unnamed, stateless layout wrapper whose children should be visited without
/// consuming a semantic depth level.
pub(crate) fn is_collapsible_walk_wrapper(
    control_type: &str,
    name: Option<&str>,
    value: Option<&str>,
    help_text: Option<&str>,
    full_description: Option<&str>,
    automation_id: Option<&str>,
    aria_role: Option<&str>,
    enabled: Option<bool>,
    focused: Option<bool>,
    selected: Option<bool>,
    expanded: Option<bool>,
    has_range: bool,
    actions: &[String],
) -> bool {
    if !is_layout_wrapper_type(control_type) {
        return false;
    }
    if !actions.is_empty()
        || enabled == Some(false)
        || focused == Some(true)
        || selected == Some(true)
        || expanded.is_some()
        || has_range
    {
        return false;
    }
    let has_text = |opt: Option<&str>| opt.is_some_and(|s| !s.trim().is_empty());
    if has_text(name) || has_text(value) || has_text(help_text) || has_text(full_description) {
        return false;
    }
    if automation_id.is_some_and(is_semantic_automation_id) {
        return false;
    }
    if aria_role.is_some_and(|role| is_meaningful_aria_role(control_type, role)) {
        return false;
    }
    true
}

fn project_branch(branch: Branch, dropped: &mut Vec<UiaNode>) -> Vec<Branch> {
    let Branch { node, children } = branch;
    let children: Vec<Branch> = children
        .into_iter()
        .flat_map(|child| project_branch(child, dropped))
        .collect();

    let mut merged: Vec<Branch> = Vec::new();
    let parent_label = primary_label(&node);

    for child in children {
        if text_only(&child)
            && child.node.in_web_content == node.in_web_content
            && !parent_label.is_empty()
            && same_normalized_text(primary_label(&child.node), parent_label)
        {
            dropped.push(child.node);
            continue;
        }
        if text_only(&child) {
            if let Some(previous) = merged.last_mut().filter(|previous| {
                text_only(previous) && previous.node.in_web_content == child.node.in_web_content
            }) {
                let combined = format!(
                    "{}\n{}",
                    primary_label(&previous.node),
                    primary_label(&child.node)
                );
                previous.node.name = Some(combined);
                previous.node.value = None;
                previous.node.help_text = None;
                previous.node.full_description = None;
                dropped.push(child.node);
                continue;
            }
        }
        merged.push(child);
    }

    // If a single remaining (or merged) plain Text child matches the parent's label,
    // drop it as redundant (e.g., Button "New Chat" wrapping [Text "New", Text "Chat"]).
    if merged.len() == 1
        && text_only(&merged[0])
        && merged[0].node.in_web_content == node.in_web_content
        && !parent_label.is_empty()
        && same_normalized_text(primary_label(&merged[0].node), parent_label)
    {
        if let Some(redundant) = merged.pop() {
            dropped.push(redundant.node);
        }
    }

    let descriptive = has_descriptive_content(&node);
    let layout = is_layout_wrapper_type(&node.control_type);

    // Rule A: Collapse unnamed, stateless layout wrappers so children lift up.
    if !protected(&node) && !descriptive && layout && node.enabled != Some(false) {
        dropped.push(node);
        return merged;
    }

    // Rule B: Collapse a plain layout wrapper whose sole child carries the exact same label.
    if !protected(&node)
        && matches!(node.control_type.as_str(), "Group" | "Pane" | "Custom")
        && label_only(&node)
        && merged.len() == 1
        && merged[0].node.in_web_content == node.in_web_content
        && !parent_label.is_empty()
        && same_normalized_text(primary_label(&merged[0].node), parent_label)
    {
        dropped.push(node);
        return merged;
    }

    let context = is_context_container(&node.control_type);

    // Rule C: Prune empty unnamed non-actionable leaves (including unnamed disabled noise),
    // while preserving named/described disabled controls and context containers.
    if node.enabled == Some(false)
        && node.focused != Some(true)
        && node.element_index.is_none()
        && !descriptive
        && merged.is_empty()
        && !context
    {
        dropped.push(node);
        return Vec::new();
    }
    if !protected(&node) && !descriptive && merged.is_empty() && !context {
        dropped.push(node);
        return Vec::new();
    }

    vec![Branch {
        node,
        children: merged,
    }]
}

/// Project and prune a flat DFS list of `UiaNode`s, reassigning compact
/// `depth`, contiguous top-down `element_index` (`0..k`), and remapped
/// `parent_element_index`.
///
/// Returns `(projected_nodes, dropped_nodes)` so callers owning raw COM
/// pointers (`element_ptr != 0`) can safely release every dropped node.
pub(crate) fn project_nodes_with_dropped(nodes: Vec<UiaNode>) -> (Vec<UiaNode>, Vec<UiaNode>) {
    fn collect(
        input: &mut std::iter::Peekable<std::vec::IntoIter<UiaNode>>,
        min_depth: usize,
    ) -> Vec<Branch> {
        let mut branches = Vec::new();
        while input.peek().is_some_and(|node| node.depth >= min_depth) {
            let node = input.next().expect("peeked");
            let children = collect(input, node.depth + 1);
            branches.push(Branch { node, children });
        }
        branches
    }

    fn flatten(
        branch: Branch,
        depth: usize,
        parent_actionable_idx: Option<usize>,
        next_index: &mut usize,
        out: &mut Vec<UiaNode>,
    ) {
        let Branch { mut node, children } = branch;
        node.depth = depth;
        node.parent_element_index = parent_actionable_idx;
        // Promote every surviving live non-Window node (except disabled MenuItem) to
        // a contiguous actionable index, matching macOS's `promote_projected_app_nodes`.
        // This ensures rendered `[N]` IDs are always clickable/scrollable (including
        // Electron/web clickable `Group`/`Text` nodes that omit UIA InvokePattern) and
        // never trigger "The ID is not actionable in this window".
        let promote_live_node = node.element_ptr != 0
            && !matches!(node.control_type.as_str(), "Window")
            && !(node.control_type == "MenuItem" && node.enabled == Some(false));
        if node.element_index.is_some() || promote_live_node {
            let idx = *next_index;
            *next_index += 1;
            node.element_index = Some(idx);
        }
        let child_parent = node.element_index.or(parent_actionable_idx);
        out.push(node);
        for child in children {
            flatten(child, depth + 1, child_parent, next_index, out);
        }
    }

    let roots = collect(&mut nodes.into_iter().peekable(), 0);
    let mut dropped = Vec::new();
    let mut projected = Vec::new();
    let mut next_index = 0usize;
    for root in roots
        .into_iter()
        .flat_map(|branch| project_branch(branch, &mut dropped))
    {
        flatten(root, 0, None, &mut next_index, &mut projected);
    }
    (projected, dropped)
}

/// Convenience wrapper for detached / test nodes (`element_ptr == 0`).
#[allow(dead_code)]
pub(crate) fn project_nodes(nodes: Vec<UiaNode>) -> Vec<UiaNode> {
    project_nodes_with_dropped(nodes).0
}

/// Filter out boilerplate default actions that merely repeat the control type's
/// obvious primary interaction, returning only genuinely informative secondary
/// actions (deduplicated, preserving order).
pub(crate) fn secondary_actions(node: &UiaNode) -> Vec<&str> {
    let ct = node.control_type.as_str();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for action in &node.actions {
        let a = action.as_str();
        let is_boilerplate = match a {
            // `text` from TextPattern is never an actionable command to display.
            "text" => true,
            "invoke" => matches!(
                ct,
                "Button"
                    | "SplitButton"
                    | "Hyperlink"
                    | "MenuItem"
                    | "TabItem"
                    | "ListItem"
                    | "TreeItem"
                    | "DataItem"
                    | "CheckBox"
                    | "RadioButton"
                    | "HeaderItem"
            ),
            "toggle" => matches!(ct, "CheckBox" | "RadioButton"),
            "select" => matches!(
                ct,
                "ListItem" | "TabItem" | "TreeItem" | "DataItem" | "RadioButton" | "MenuItem" | "ComboBox"
            ),
            "set_value" => matches!(ct, "Edit" | "ComboBox" | "Slider" | "Spinner"),
            "expand" => {
                ct == "ComboBox"
                    || (node.expanded.is_some() && matches!(ct, "TreeItem" | "MenuItem"))
            }
            "scroll" => ct == "ScrollBar",
            _ => false,
        };
        if !is_boilerplate && seen.insert(a) {
            out.push(a);
        }
    }
    out
}

fn is_toggle_control(node: &UiaNode) -> bool {
    matches!(node.control_type.as_str(), "CheckBox" | "RadioButton")
        || node.actions.iter().any(|a| a == "toggle")
}

fn format_range_bound(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// Format the compact, high-signal app accessibility body for a `UiaNode`.
///
/// Shared by `format_app_revision_body` (`app-tree-v1`) and `format_node_line`.
pub(crate) fn format_app_body(node: &UiaNode) -> String {
    let label = primary_label(node);
    let quote = |value: &str| serde_json::to_string(value).expect("string serializes");
    let mut fields = vec![node.control_type.clone(), quote(label)];

    if let Some(role) = meaningful_aria_role(node) {
        fields.push(format!("role={role}"));
    }

    if let Some(value) = node
        .value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty() && !same_normalized_text(value, label))
    {
        fields.push(format!("value={}", quote(value)));
    }

    if let Some(desc) = distinct_description(node, label) {
        fields.push(format!("desc={}", quote(&desc)));
    }

    if let Some(id) = semantic_automation_id(node).filter(|id| !same_normalized_text(id, label)) {
        fields.push(format!("id={id}"));
    }

    if node.enabled == Some(false) {
        fields.push("disabled".to_owned());
    }
    if node.focused == Some(true) {
        fields.push("focused".to_owned());
    }
    match node.expanded {
        Some(true) => fields.push("expanded".to_owned()),
        Some(false) => fields.push("collapsed".to_owned()),
        None => {}
    }
    if node.selected == Some(true) {
        if is_toggle_control(node) {
            fields.push("checked".to_owned());
        } else {
            fields.push("selected".to_owned());
        }
    }
    if has_renderable_range(node) {
        let min = format_range_bound(node.min_value.expect("checked"));
        let max = format_range_bound(node.max_value.expect("checked"));
        fields.push(format!("range={min}..{max}"));
    }

    let secondary = secondary_actions(node);
    if !secondary.is_empty() {
        fields.push(format!(
            "actions={}",
            serde_json::to_string(&secondary).expect("actions serialize")
        ));
    }

    fields.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(control_type: &str, name: &str, depth: usize, index: Option<usize>) -> UiaNode {
        UiaNode {
            element_index: index,
            control_type: control_type.into(),
            name: (!name.is_empty()).then(|| name.into()),
            depth,
            ..Default::default()
        }
    }

    #[test]
    fn unnamed_layout_wrapper_chains_collapse_and_assign_contiguous_ids() {
        let mut save_btn = node("Button", "Save", 4, Some(358));
        save_btn.actions = vec!["invoke".into()];
        save_btn.element_ptr = 101;

        let mut more_btn = node("Button", "More", 6, Some(9));
        more_btn.actions = vec!["invoke".into()];
        more_btn.element_ptr = 102;

        let mut search_edit = node("Edit", "Search", 3, Some(360));
        search_edit.actions = vec!["set_value".into()];
        search_edit.element_ptr = 103;

        let (projected, dropped) = project_nodes_with_dropped(vec![
            node("Window", "Editor", 0, None),
            node("Pane", "", 1, None),
            node("Group", "", 2, None),
            node("Custom", "", 3, None),
            save_btn,
            node("Text", "Save", 5, None),
            node("Group", "", 5, None),
            more_btn,
            node("Pane", "", 1, None),
            node("Group", "Toolbar", 2, None),
            search_edit,
        ]);

        // Dropped: 4 empty wrappers (Pane, Group, Custom, Group, Pane = 5) + 1 redundant Text = 6.
        assert_eq!(dropped.len(), 6);

        assert_eq!(
            projected
                .iter()
                .map(|n| (
                    n.control_type.as_str(),
                    n.name.as_deref(),
                    n.depth,
                    n.element_index,
                    n.parent_element_index
                ))
                .collect::<Vec<_>>(),
            vec![
                ("Window", Some("Editor"), 0, None, None),
                ("Button", Some("Save"), 1, Some(0), None),
                ("Button", Some("More"), 2, Some(1), Some(0)),
                ("Group", Some("Toolbar"), 1, None, None),
                ("Edit", Some("Search"), 2, Some(2), None),
            ]
        );
    }

    #[test]
    fn redundant_child_text_deduplicates_including_split_text_siblings() {
        let mut btn = node("Button", "New Chat", 1, Some(0));
        btn.actions = vec!["invoke".into()];
        let projected = project_nodes(vec![
            node("Window", "App", 0, None),
            btn,
            node("Text", "New", 2, None),
            node("Text", "Chat", 2, None),
            node("Text", "Distinct", 1, None),
            node("Text", "Second line", 1, None),
        ]);
        assert_eq!(projected.len(), 3);
        assert_eq!(projected[1].control_type, "Button");
        assert_eq!(projected[2].control_type, "Text");
        assert_eq!(projected[2].name.as_deref(), Some("Distinct\nSecond line"));
    }

    #[test]
    fn plain_text_merging_respects_web_content_boundary() {
        let mut web_text = node("Text", "Web line", 1, None);
        web_text.in_web_content = true;
        let projected = project_nodes(vec![
            node("Window", "Browser", 0, None),
            node("Text", "Chrome line", 1, None),
            web_text,
        ]);
        assert_eq!(projected.len(), 3);
        assert!(!projected[1].in_web_content);
        assert!(projected[2].in_web_content);
    }

    #[test]
    fn duplicate_label_group_collapses_into_its_sole_child() {
        let mut btn = node("Button", "Account", 2, Some(5));
        btn.actions = vec!["invoke".into()];
        let projected = project_nodes(vec![
            node("Window", "App", 0, None),
            node("Group", "Account", 1, None),
            btn,
        ]);
        assert_eq!(projected.len(), 2);
        assert_eq!(projected[1].control_type, "Button");
        assert_eq!(projected[1].depth, 1);
        assert_eq!(projected[1].element_index, Some(0));
    }

    #[test]
    fn disabled_interactive_controls_remain_visible_while_empty_disabled_noise_prunes() {
        let mut disabled_submit = node("Button", "Submit", 1, None);
        disabled_submit.enabled = Some(false);

        let mut disabled_icon = node("Button", "?", 1, None);
        disabled_icon.enabled = Some(false);
        disabled_icon.full_description = Some("Help".into());

        let mut empty_disabled = node("Button", "", 1, None);
        empty_disabled.enabled = Some(false);

        let projected = project_nodes(vec![
            node("Window", "Dialog", 0, None),
            disabled_submit,
            disabled_icon,
            empty_disabled,
        ]);
        assert_eq!(projected.len(), 3);
        assert_eq!(format_app_body(&projected[1]), r#"Button "Submit" disabled"#);
        assert_eq!(
            format_app_body(&projected[2]),
            r#"Button "?" desc="Help" disabled"#
        );
    }

    #[test]
    fn boilerplate_default_actions_are_suppressed_while_secondary_actions_survive() {
        let mut btn = node("Button", "Save", 0, Some(0));
        btn.actions = vec!["invoke".into()];
        assert_eq!(format_app_body(&btn), r#"Button "Save""#);

        let mut link = node("Hyperlink", "Docs", 0, Some(1));
        link.actions = vec!["invoke".into()];
        assert_eq!(format_app_body(&link), r#"Hyperlink "Docs""#);

        let mut menu_item = node("MenuItem", "Open", 0, Some(2));
        menu_item.actions = vec!["invoke".into()];
        assert_eq!(format_app_body(&menu_item), r#"MenuItem "Open""#);

        let mut text = node("Text", "Hello", 0, None);
        text.actions = vec!["text".into()];
        assert_eq!(format_app_body(&text), r#"Text "Hello""#);

        let mut edit = node("Edit", "Query", 0, Some(3));
        edit.actions = vec!["set_value".into(), "text".into()];
        assert_eq!(format_app_body(&edit), r#"Edit "Query""#);

        let mut item = node("ListItem", "Inbox", 0, Some(4));
        item.actions = vec!["select".into()];
        assert_eq!(format_app_body(&item), r#"ListItem "Inbox""#);

        let mut split = node("SplitButton", "Font Color", 0, Some(5));
        split.actions = vec!["invoke".into(), "expand".into()];
        assert_eq!(
            format_app_body(&split),
            r#"SplitButton "Font Color" actions=["expand"]"#
        );

        let mut scroller = node("Pane", "Messages", 0, Some(6));
        scroller.actions = vec!["scroll".into()];
        assert_eq!(
            format_app_body(&scroller),
            r#"Pane "Messages" actions=["scroll"]"#
        );
    }

    #[test]
    fn high_signal_semantic_attributes_render_cleanly() {
        // Icon-only button with FullDescription + semantic AutomationId + focus.
        let mut icon = node("Button", "?", 0, Some(0));
        icon.full_description = Some("帮助".into());
        icon.automation_id = Some("help-button".into());
        icon.focused = Some(true);
        icon.actions = vec!["invoke".into()];
        assert_eq!(
            format_app_body(&icon),
            r#"Button "?" desc="帮助" id=help-button focused"#
        );

        // Expandable TreeItem: collapsed and expanded.
        let mut tree_item = node("TreeItem", "src", 0, Some(1));
        tree_item.expanded = Some(false);
        tree_item.actions = vec!["select".into(), "expand".into()];
        assert_eq!(format_app_body(&tree_item), r#"TreeItem "src" collapsed"#);
        tree_item.expanded = Some(true);
        assert_eq!(format_app_body(&tree_item), r#"TreeItem "src" expanded"#);

        // CheckBox uses `checked`, TabItem uses `selected`.
        let mut cb = node("CheckBox", "Dark mode", 0, Some(2));
        cb.selected = Some(true);
        cb.actions = vec!["toggle".into()];
        assert_eq!(format_app_body(&cb), r#"CheckBox "Dark mode" checked"#);

        let mut tab = node("TabItem", "Settings", 0, Some(3));
        tab.selected = Some(true);
        tab.actions = vec!["select".into()];
        assert_eq!(format_app_body(&tab), r#"TabItem "Settings" selected"#);

        // Slider with range.
        let mut slider = node("Slider", "Volume", 0, Some(4));
        slider.value = Some("50".into());
        slider.min_value = Some(0.0);
        slider.max_value = Some(100.0);
        slider.actions = vec!["set_value".into()];
        assert_eq!(
            format_app_body(&slider),
            r#"Slider "Volume" value="50" range=0..100"#
        );
    }

    #[test]
    fn semantic_automation_id_filters_noisy_generated_ids() {
        for good in [
            "global-search",
            "product-rail",
            "SearchBox",
            "tab-1",
            "nav_home",
            "btn.submit",
        ] {
            assert!(is_semantic_automation_id(good), "expected semantic: {good}");
        }
        for noisy in [
            "",
            "   ",
            "12345",
            "1.2.3",
            "550e8400-e29b-41d4-a716-446655440000",
            "a1b2c3d4e5f6a7b8",
            ":r0:",
            "radix-:r3:",
            "mui-123",
            "react-select-17123456-input",
            "panel_a1b2c3d4e5f6",
            "has spaces",
            "this_identifier_is_far_too_long_to_be_concise_and_useful_in_a_tree",
        ] {
            assert!(!is_semantic_automation_id(noisy), "expected noisy: {noisy}");
        }
    }

    #[test]
    fn semantic_automation_id_preserves_landmark_container() {
        let mut rail = node("Group", "", 1, None);
        rail.automation_id = Some("product-rail".into());
        let mut btn = node("Button", "Home", 2, Some(0));
        btn.actions = vec!["invoke".into()];

        let projected = project_nodes(vec![node("Window", "App", 0, None), rail, btn]);
        assert_eq!(projected.len(), 3);
        assert_eq!(projected[1].automation_id.as_deref(), Some("product-rail"));
        assert_eq!(format_app_body(&projected[1]), r#"Group "product-rail""#);
        assert_eq!(projected[2].depth, 2);
    }
}
