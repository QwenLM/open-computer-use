//! Linux AT-SPI accessibility tree projection, pruning, and compact formatting.
//!
//! Mirrors the Windows UIA and macOS AX projection ergonomics:
//! - Iteratively collapses unnamed/empty layout wrapper chains (`filler`, `panel`,
//!   `section`, `grouping`, `scroll pane`, `redundant object`, `unknown`) so
//!   children lift up to compact indentation depth without recursion limits.
//! - Deduplicates redundant child text nodes whose label matches their parent's
//!   label (including split text siblings), and merges consecutive plain text
//!   siblings within the same `in_web_content` trust boundary.
//! - Keeps disabled interactive controls visible with the `disabled` flag.
//! - In `app_context` mode (`project_app_nodes`), promotes surviving live
//!   non-Window/non-Frame nodes (excluding disabled menu items) to contiguous
//!   top-down `element_index` (`0..k`) and remaps `parent_element_index` so
//!   `ElementCache` aligns 1:1 with rendered rows.
//! - Formats compact, high-signal lines omitting boilerplate actions and
//!   `in_web_content=true` noise while surfacing `desc="..."`, semantic `id=...`,
//!   `url="..."`, `focused`, `expanded`/`collapsed`, `checked`/`selected`,
//!   `disabled`, and `range=min..max`.

use std::collections::HashSet;

use super::AtspiNode;

struct Branch {
    node: AtspiNode,
    children: Vec<Branch>,
}

/// Returns `true` if `role` is a generic AT-SPI layout wrapper that should
/// collapse when unnamed and stateless.
pub(crate) fn is_layout_wrapper_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "filler"
            | "panel"
            | "section"
            | "grouping"
            | "scroll pane"
            | "redundant object"
            | "unknown"
    )
}

/// Returns `true` if `role` is a structural context container that provides
/// landmark hierarchy even when unnamed.
pub(crate) fn is_context_container(role: &str) -> bool {
    let lower = role.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "frame"
            | "window"
            | "dialog"
            | "alert"
            | "file chooser"
            | "menu"
            | "menu bar"
            | "popup menu"
            | "table"
            | "table row"
            | "table cell"
            | "tree table"
            | "list"
            | "list box"
            | "list item"
            | "tree"
            | "tree item"
            | "page tab list"
            | "tool bar"
            | "status bar"
    ) || lower.contains("document")
}

fn is_plain_text_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "label" | "static" | "static text"
    )
}

fn is_window_or_frame_role(role: &str) -> bool {
    matches!(role.trim().to_ascii_lowercase().as_str(), "window" | "frame")
}

fn is_disabled_menu_item(node: &AtspiNode) -> bool {
    node.enabled == Some(false)
        && matches!(
            node.role.trim().to_ascii_lowercase().as_str(),
            "menu item" | "check menu item" | "radio menu item"
        )
}

/// Returns `true` when `role` is a generic wrapper and `aria_role` adds
/// meaningful landmark or widget semantics.
pub(crate) fn is_meaningful_aria_role(role: &str, aria_role: &str) -> bool {
    if !is_layout_wrapper_role(role) {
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

pub(crate) fn meaningful_aria_role(node: &AtspiNode) -> Option<&str> {
    let role = node.aria_role.as_deref()?.trim();
    is_meaningful_aria_role(&node.role, role).then_some(role)
}

/// Returns `true` when `raw` is a concise, human-authored semantic accessible
/// ID (e.g. `global-search`, `product-rail`, `SearchBox`, `tab-1`) rather than
/// a generated numeric ID, UUID, hex hash, or framework auto-ID.
pub(crate) fn is_semantic_accessible_id(raw: &str) -> bool {
    let id = raw.trim();
    if id.is_empty() || id.len() > 48 {
        return false;
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return false;
    }
    if !id.bytes().any(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    if is_uuid_like(id) || is_long_hex_token(id) {
        return false;
    }
    let lower = id.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("view_") {
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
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

pub(crate) fn semantic_accessible_id(node: &AtspiNode) -> Option<&str> {
    node.accessible_id
        .as_deref()
        .map(str::trim)
        .filter(|id| is_semantic_accessible_id(id))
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

fn primary_label(node: &AtspiNode) -> &str {
    node.name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            node.description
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
        .or_else(|| semantic_accessible_id(node))
        .unwrap_or_default()
}

fn distinct_description<'a>(node: &'a AtspiNode, label: &str) -> Option<&'a str> {
    let desc = node.description.as_deref()?.trim();
    if desc.is_empty() || same_normalized_text(desc, label) {
        return None;
    }
    if let Some(val) = node.value.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if same_normalized_text(desc, val) {
            return None;
        }
    }
    Some(desc)
}

fn has_renderable_range(node: &AtspiNode) -> bool {
    let (Some(min), Some(max)) = (node.min_value, node.max_value) else {
        return false;
    };
    let lower = node.role.trim().to_ascii_lowercase();
    let binary_control = min == 0.0
        && max == 1.0
        && matches!(
            lower.as_str(),
            "button" | "push button" | "check box" | "checkbox" | "radio button" | "toggle button"
        );
    min.is_finite() && max.is_finite() && max > min && !binary_control
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProjectionMode {
    Compact,
    App,
}

fn is_boilerplate_or_inherited_action(action: &str) -> bool {
    let norm = normalized_action_token(action);
    matches!(
        norm.as_str(),
        "showcontextmenu"
            | "scrolltopoint"
            | "scrolltovisible"
            | "showmenu"
            | "dodefault"
            | "clickancestor"
    )
}

fn has_meaningful_app_action(node: &AtspiNode) -> bool {
    node.actions.iter().any(|action| {
        let trimmed = action.trim();
        !trimmed.is_empty() && !is_boilerplate_or_inherited_action(trimmed)
    })
}

fn same_compact_text(left: &str, right: &str) -> bool {
    same_normalized_text(left, right)
        || left
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .eq(right.chars().filter(|ch| !ch.is_whitespace()))
}

fn protected(node: &AtspiNode, mode: ProjectionMode) -> bool {
    let stateful = node.focused == Some(true)
        || node.selected == Some(true)
        || node.checked == Some(true)
        || node.expanded.is_some();
    match mode {
        ProjectionMode::Compact => {
            node.element_index.is_some() || !node.actions.is_empty() || stateful
        }
        ProjectionMode::App => {
            if stateful {
                return true;
            }
            if is_layout_wrapper_role(&node.role) || is_plain_text_role(&node.role) {
                return has_meaningful_app_action(node);
            }
            node.element_index.is_some() || !node.actions.is_empty()
        }
    }
}

fn label_only(node: &AtspiNode) -> bool {
    let label = primary_label(node);
    node.enabled != Some(false)
        && distinct_description(node, label).is_none()
        && semantic_accessible_id(node).is_none()
        && meaningful_aria_role(node).is_none()
        && node.url.as_deref().is_none_or(|u| u.trim().is_empty())
        && node.selected != Some(true)
        && node.checked != Some(true)
        && node.focused != Some(true)
        && node.expanded.is_none()
        && !has_renderable_range(node)
        && [
            node.name.as_deref(),
            node.value.as_deref(),
            node.description.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .all(|v| same_normalized_text(v, label))
}

fn text_only(branch: &Branch, mode: ProjectionMode) -> bool {
    is_plain_text_role(&branch.node.role)
        && branch.children.is_empty()
        && !protected(&branch.node, mode)
        && label_only(&branch.node)
}

fn has_descriptive_content(node: &AtspiNode) -> bool {
    !primary_label(node).is_empty()
        || node.value.as_deref().is_some_and(|v| !v.trim().is_empty())
        || node
            .description
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
        || node.url.as_deref().is_some_and(|v| !v.trim().is_empty())
        || semantic_accessible_id(node).is_some()
        || meaningful_aria_role(node).is_some()
        || node.selected == Some(true)
        || node.checked == Some(true)
        || node.focused == Some(true)
        || node.expanded.is_some()
        || has_renderable_range(node)
}

/// Build a forest of `Branch` trees from a flat DFS-ordered `Vec<AtspiNode>`
/// completely iteratively (safe at arbitrary depth).
fn collect_branches(nodes: Vec<AtspiNode>) -> Vec<Branch> {
    let mut roots: Vec<Branch> = Vec::new();
    let mut stack: Vec<(usize, Branch)> = Vec::new();
    for node in nodes {
        let depth = node.depth;
        while stack.last().is_some_and(|(d, _)| *d >= depth) {
            let (_, completed) = stack.pop().expect("checked non-empty");
            if let Some((_, parent)) = stack.last_mut() {
                parent.children.push(completed);
            } else {
                roots.push(completed);
            }
        }
        stack.push((
            depth,
            Branch {
                node,
                children: Vec::new(),
            },
        ));
    }
    while let Some((_, completed)) = stack.pop() {
        if let Some((_, parent)) = stack.last_mut() {
            parent.children.push(completed);
        } else {
            roots.push(completed);
        }
    }
    roots
}

/// Apply bottom-up projection rules to a node whose children have already been
/// projected. Mirrors `platform-windows/src/uia/projection.rs::project_branch`.
fn reduce_branch(node: AtspiNode, children: Vec<Branch>, mode: ProjectionMode) -> Vec<Branch> {
    let mut merged: Vec<Branch> = Vec::new();
    let parent_label = primary_label(&node);

    for child in children {
        if text_only(&child, mode)
            && child.node.in_web_content == node.in_web_content
            && !parent_label.is_empty()
            && same_compact_text(primary_label(&child.node), parent_label)
        {
            continue;
        }
        if text_only(&child, mode) {
            if let Some(previous) = merged.last_mut().filter(|previous| {
                text_only(previous, mode)
                    && previous.node.in_web_content == child.node.in_web_content
            }) {
                let combined = format!(
                    "{}\n{}",
                    primary_label(&previous.node),
                    primary_label(&child.node)
                );
                previous.node.name = Some(combined);
                previous.node.value = None;
                previous.node.description = None;
                continue;
            }
        }
        merged.push(child);
    }

    // If a single remaining (or merged) plain text child matches the parent's
    // label, drop it as redundant (e.g. button "New Chat" wrapping
    // [label "New", label "Chat"]).
    if merged.len() == 1
        && text_only(&merged[0], mode)
        && merged[0].node.in_web_content == node.in_web_content
        && !parent_label.is_empty()
        && same_compact_text(primary_label(&merged[0].node), parent_label)
    {
        merged.pop();
    }

    let descriptive = has_descriptive_content(&node);
    let layout = is_layout_wrapper_role(&node.role);
    let is_protected = protected(&node, mode);

    // Rule A: Collapse unnamed, stateless layout wrappers so children lift up.
    if !is_protected && !descriptive && layout && node.enabled != Some(false) {
        return merged;
    }

    // Rule B: Collapse a plain layout wrapper whose sole child carries the
    // exact same normalized label within the same trust boundary.
    if !is_protected
        && layout
        && label_only(&node)
        && merged.len() == 1
        && merged[0].node.in_web_content == node.in_web_content
        && !parent_label.is_empty()
        && same_compact_text(primary_label(&merged[0].node), parent_label)
    {
        return merged;
    }

    let context = is_context_container(&node.role);

    // Rule C: Prune empty unnamed non-actionable leaves (including unnamed
    // disabled noise), while preserving protected controls, named/described
    // disabled controls, and context containers.
    if !is_protected && !descriptive && merged.is_empty() && !context {
        return Vec::new();
    }

    vec![Branch {
        node,
        children: merged,
    }]
}

/// Iterative post-order projection of a forest of `Branch` trees. Produces the
/// exact same result as recursive bottom-up `project_branch`, without risk of
/// stack overflow on 5,000+ deep wrapper chains.
fn project_forest(roots: Vec<Branch>, mode: ProjectionMode) -> Vec<Branch> {
    struct Frame {
        node: AtspiNode,
        remaining: Vec<Branch>,
        projected_children: Vec<Branch>,
    }

    let mut out_roots = Vec::new();
    for root in roots {
        let mut remaining_root = root.children;
        remaining_root.reverse();
        let mut stack = vec![Frame {
            node: root.node,
            remaining: remaining_root,
            projected_children: Vec::new(),
        }];

        while let Some(mut top) = stack.pop() {
            if let Some(next_child) = top.remaining.pop() {
                let mut child_rem = next_child.children;
                child_rem.reverse();
                stack.push(top);
                stack.push(Frame {
                    node: next_child.node,
                    remaining: child_rem,
                    projected_children: Vec::new(),
                });
            } else {
                let reduced = reduce_branch(top.node, top.projected_children, mode);
                if let Some(parent) = stack.last_mut() {
                    parent.projected_children.extend(reduced);
                } else {
                    out_roots.extend(reduced);
                }
            }
        }
    }
    out_roots
}

/// Iteratively flatten projected branches into DFS pre-order with compact
/// `depth` and remapped `parent_element_index`.
///
/// When `promote_live` is `true` (`app_context` mode), every surviving live
/// non-Window/non-Frame node (excluding disabled menu items) is promoted to a
/// contiguous top-down index `0..k`, and `element_key` is updated to match.
/// When `promote_live` is `false` (`compact` mode), existing native
/// `element_index` values are preserved unchanged.
fn flatten_forest(roots: Vec<Branch>, promote_live: bool) -> Vec<AtspiNode> {
    let mut out = Vec::new();
    let mut next_index = 0usize;
    let mut stack: Vec<(Branch, usize, Option<usize>)> = roots
        .into_iter()
        .rev()
        .map(|branch| (branch, 0, None))
        .collect();

    while let Some((Branch { mut node, children }, depth, parent_actionable_idx)) = stack.pop() {
        node.depth = depth;
        node.parent_element_index = parent_actionable_idx;
        if promote_live {
            let promote_live_node = node.identity.is_some()
                && !is_window_or_frame_role(&node.role)
                && !is_disabled_menu_item(&node);
            if node.element_index.is_some() || promote_live_node {
                let idx = next_index;
                next_index += 1;
                node.element_index = Some(idx);
                node.element_key = idx as u64;
            }
        }
        let child_parent = node.element_index.or(parent_actionable_idx);
        out.push(node);
        for child in children.into_iter().rev() {
            stack.push((child, depth + 1, child_parent));
        }
    }
    out
}

/// Project presentation only (`accessibility-v1`): collapses wrappers, merges
/// split static text, and deduplicates redundant labels while preserving native
/// actionable indices and identities unchanged.
pub(crate) fn compact(nodes: Vec<AtspiNode>) -> Vec<AtspiNode> {
    let forest = collect_branches(nodes);
    let projected = project_forest(forest, ProjectionMode::Compact);
    flatten_forest(projected, false)
}

/// Full `app_context` (`app-tree-v1`) projection: runs wrapper collapse,
/// split-text merging, and parent-label deduplication, then promotes every
/// surviving live non-Window/non-Frame node (excluding disabled menu items) to
/// contiguous top-down clickable indices `0..k`.
pub(crate) fn project_app_nodes(nodes: Vec<AtspiNode>) -> Vec<AtspiNode> {
    let forest = collect_branches(nodes);
    let projected = project_forest(forest, ProjectionMode::App);
    flatten_forest(projected, true)
}

fn normalized_action_token(name: &str) -> String {
    name.rsplit('.')
        .next()
        .unwrap_or(name)
        .trim()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Filter out boilerplate AT-SPI actions (`showContextMenu`, `scrollToPoint`,
/// `scrollToVisible`, `showMenu`, `doDefault`, and the primary activation verb)
/// returning only genuinely informative secondary actions (deduplicated, order
/// preserved).
pub(crate) fn secondary_actions(node: &AtspiNode) -> Vec<&str> {
    let primary = super::native::activation_index(&node.role, &node.actions);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for (index, action) in node.actions.iter().enumerate() {
        let a = action.trim();
        if a.is_empty() || Some(index) == primary {
            continue;
        }
        let norm = normalized_action_token(a);
        let is_boilerplate = matches!(
            norm.as_str(),
            "showcontextmenu" | "scrolltopoint" | "scrolltovisible" | "showmenu" | "dodefault"
        );
        if !is_boilerplate && seen.insert(a) {
            out.push(a);
        }
    }
    out
}

fn is_toggle_role(role: &str) -> bool {
    matches!(
        role.trim().to_ascii_lowercase().as_str(),
        "check box"
            | "checkbox"
            | "radio button"
            | "toggle button"
            | "switch"
            | "check menu item"
            | "radio menu item"
    )
}

fn format_range_bound(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// Format the compact, high-signal app accessibility body for an `AtspiNode`.
///
/// Shared by `format_app_revision_body` (`app-tree-v1`) and `format_app_line`.
/// Deliberately omits `in_web_content=true` (preserved on struct/JSON).
pub(crate) fn format_app_body(node: &AtspiNode) -> String {
    let label = primary_label(node);
    let quote = |value: &str| serde_json::to_string(value).expect("string serializes");
    let mut fields = vec![format!("<{}>", node.role), quote(label)];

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
        fields.push(format!("desc={}", quote(desc)));
    }

    if let Some(id) = semantic_accessible_id(node).filter(|id| !same_normalized_text(id, label)) {
        fields.push(format!("id={id}"));
    }

    if let Some(url) = node
        .url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty() && !same_normalized_text(url, label))
    {
        fields.push(format!("url={}", quote(url)));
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
    if node.checked == Some(true) {
        fields.push("checked".to_owned());
    } else if node.selected == Some(true) {
        if is_toggle_role(&node.role) {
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

/// Format a single `app-tree-v1` markdown line with clean 2-space indent.
pub(crate) fn format_app_line(node: &AtspiNode) -> String {
    let indent = "  ".repeat(node.depth);
    let body = format_app_body(node);
    match node.element_index {
        Some(idx) => format!("{indent}- [{idx}] {body}"),
        None => format!("{indent}- {body}"),
    }
}

/// Render projected `app-tree-v1` nodes into clean 2-space indented markdown.
pub(crate) fn render_app_tree(nodes: &[AtspiNode]) -> String {
    if nodes.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for node in nodes {
        out.push_str(&format_app_line(node));
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atspi::AtspiIdentity;

    fn node(role: &str, text: &str, depth: usize, index: Option<usize>) -> AtspiNode {
        AtspiNode {
            role: role.into(),
            name: (!text.is_empty()).then(|| text.into()),
            depth,
            element_index: index,
            identity: Some(AtspiIdentity {
                unique_owner: ":1.2".into(),
                object_path: format!("/{role}/{depth}/{index:?}"),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn folds_layout_and_duplicate_labels_without_changing_controls() {
        let button = node("push button", "Save", 3, Some(7));
        let projected = compact(vec![
            node("frame", "Document", 0, None),
            node("panel", "", 1, None),
            node("panel", "Save", 2, None),
            button.clone(),
            node("label", "Save", 4, None),
        ]);
        assert_eq!(projected.len(), 2);
        assert_eq!(projected[1].element_index, Some(7));
        assert_eq!(projected[1].identity, button.identity);
        assert_eq!(projected[1].depth, 1);
    }

    #[test]
    fn recursive_wrapper_collapse_handles_all_atspi_wrappers_and_split_text_dedup() {
        let mut btn = node("push button", "New Chat", 5, Some(12));
        btn.actions = vec!["click".into()];
        let projected = compact(vec![
            node("frame", "App", 0, None),
            node("filler", "", 1, None),
            node("grouping", "", 2, None),
            node("scroll pane", "", 3, None),
            node("redundant object", "", 4, None),
            btn,
            node("label", "New", 6, None),
            node("static text", "Chat", 6, None),
        ]);
        assert_eq!(projected.len(), 2);
        assert_eq!(projected[0].role, "frame");
        assert_eq!(projected[1].role, "push button");
        assert_eq!(projected[1].depth, 1);
        assert_eq!(projected[1].element_index, Some(12));
    }

    #[test]
    fn merges_static_siblings_but_keeps_table_and_web_boundaries() {
        let mut web = node("label", "web", 1, None);
        web.in_web_content = true;
        let projected = compact(vec![
            node("frame", "Document", 0, None),
            node("label", "first", 1, None),
            node("static", "second", 1, None),
            web,
            node("table row", "", 1, None),
            node("label", "row one", 2, None),
            node("table row", "", 1, None),
            node("label", "row two", 2, None),
        ]);
        assert_eq!(projected.len(), 7);
        assert_eq!(primary_label(&projected[1]), "first\nsecond");
        assert_eq!(primary_label(&projected[2]), "web");
        assert_eq!(primary_label(&projected[4]), "row one");
        assert_eq!(primary_label(&projected[6]), "row two");
    }

    #[test]
    fn preserves_empty_values_states_actions_and_action_ancestry() {
        let mut field = node("entry", "Name", 0, Some(4));
        field.value = Some(String::new());
        let mut focused = node("panel", "", 1, None);
        focused.focused = Some(true);
        let mut disabled = node("push button", "", 1, None);
        disabled.enabled = Some(false);
        disabled.actions = vec!["click".into()];
        let mut selected = node("list item", "", 1, None);
        selected.selected = Some(true);
        let projected = compact(vec![
            field,
            focused,
            disabled,
            selected,
            node("entry", "Child", 1, Some(9)),
        ]);
        assert_eq!(projected.len(), 5);
        assert_eq!(projected[0].value.as_deref(), Some(""));
        assert_eq!(projected[1].focused, Some(true));
        assert_eq!(projected[2].actions, ["click"]);
        assert_eq!(projected[3].selected, Some(true));
        assert_eq!(projected[4].parent_element_index, Some(4));
    }

    #[test]
    fn deep_empty_layout_is_iterative() {
        let mut nodes = (0..5000)
            .map(|depth| node("panel", "", depth, None))
            .collect::<Vec<_>>();
        nodes.push(node("entry", "End", 5000, Some(0)));
        let projected = compact(nodes);
        assert_eq!(projected.len(), 1);
        assert_eq!(projected[0].depth, 0);
        assert_eq!(projected[0].element_index, Some(0));
    }

    #[test]
    fn redundant_form_shrinks_without_losing_field_values_or_tokens() {
        let mut nodes = vec![node("frame", "Profile", 0, None)];
        for index in 0..8 {
            nodes.push(node("panel", "", 1, None));
            let label = format!("Field {index}");
            let mut field = node("entry", &label, 2, Some(index));
            field.value = Some(format!("value {index}"));
            nodes.push(field);
            nodes.push(node("label", &label, 3, None));
        }
        let render = |nodes: &[AtspiNode]| {
            nodes
                .iter()
                .map(super::super::format_revision_body)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let full = render(&nodes);
        let projected = compact(nodes.clone());
        let compact_text = render(&projected);
        assert!(compact_text.len() < full.len());
        assert_eq!(projected.len(), 9);
        for original in nodes.iter().filter(|node| node.element_index.is_some()) {
            let retained = projected
                .iter()
                .find(|node| node.element_index == original.element_index)
                .unwrap();
            assert_eq!(retained.identity, original.identity);
            assert_eq!(retained.value, original.value);
            assert_eq!(retained.actions, original.actions);
        }
    }

    #[test]
    fn app_projection_promotes_live_nodes_contiguously_and_skips_windows_and_disabled_menus() {
        let mut disabled_menu = node("menu item", "Undo", 2, None);
        disabled_menu.enabled = Some(false);
        let mut enabled_menu = node("menu item", "Copy", 2, None);
        enabled_menu.enabled = Some(true);
        let clickable_label = node("label", "Open settings", 2, None);
        let mut save_btn = node("push button", "Save", 3, Some(99));
        save_btn.actions = vec!["click".into()];

        let projected = project_app_nodes(vec![
            node("frame", "Editor", 0, None),
            node("panel", "", 1, None),
            disabled_menu,
            enabled_menu,
            clickable_label,
            save_btn,
        ]);

        assert_eq!(
            projected
                .iter()
                .map(|n| (n.role.as_str(), n.name.as_deref(), n.depth, n.element_index))
                .collect::<Vec<_>>(),
            vec![
                ("frame", Some("Editor"), 0, None),
                ("menu item", Some("Undo"), 1, None),
                ("menu item", Some("Copy"), 1, Some(0)),
                ("label", Some("Open settings"), 1, Some(1)),
                ("push button", Some("Save"), 2, Some(2)),
            ]
        );
        assert_eq!(projected[4].parent_element_index, Some(1));
        assert_eq!(projected[4].element_key, 2);
    }

    #[test]
    fn app_body_suppresses_boilerplate_actions_and_in_web_content_and_emits_rich_fields() {
        let mut doc = node("document web", "Docs", 1, Some(0));
        doc.url = Some("https://example.org/docs".into());
        doc.in_web_content = true;
        let doc_body = format_app_body(&doc);
        assert!(doc_body.contains("url=\"https://example.org/docs\""));
        assert!(!doc_body.contains("in_web_content"));

        let mut slider = node("slider", "Volume", 2, Some(1));
        slider.value = Some("50".into());
        slider.description = Some("Master output volume".into());
        slider.accessible_id = Some("master-volume".into());
        slider.focused = Some(true);
        slider.expanded = Some(false);
        slider.min_value = Some(0.0);
        slider.max_value = Some(100.0);
        slider.in_web_content = true;
        slider.actions = vec![
            "activate".into(),
            "showContextMenu".into(),
            "scrollToPoint".into(),
            "scrollToVisible".into(),
            "showMenu".into(),
            "doDefault".into(),
            "customAction".into(),
        ];
        let body = format_app_body(&slider);
        assert_eq!(
            body,
            "<slider> \"Volume\" value=\"50\" desc=\"Master output volume\" id=master-volume focused collapsed range=0..100 actions=[\"customAction\"]"
        );
        assert!(!body.contains("in_web_content"));
    }

    #[test]
    fn semantic_accessible_id_filters_generated_noise() {
        assert!(is_semantic_accessible_id("global-search"));
        assert!(is_semantic_accessible_id("tab-1"));
        assert!(is_semantic_accessible_id("SearchBox"));
        assert!(!is_semantic_accessible_id("12345"));
        assert!(!is_semantic_accessible_id(":r0:"));
        assert!(!is_semantic_accessible_id("radix-123"));
        assert!(!is_semantic_accessible_id("view_1"));
        assert!(!is_semantic_accessible_id("view_42"));
        assert!(is_semantic_accessible_id("view_details"));
        assert!(!is_semantic_accessible_id("550e8400-e29b-41d4-a716-446655440000"));
        assert!(!is_semantic_accessible_id("panel_a1b2c3d4e5f6"));
    }

    #[test]
    fn app_projection_collapses_preindexed_chromium_wrappers_and_dedups_static_children() {
        let mut p1 = node("panel", "", 1, Some(10));
        p1.actions = vec!["showContextMenu".into()];
        let mut p2 = node("panel", "", 2, Some(11));
        p2.actions = vec!["showContextMenu".into(), "scrollToPoint".into()];
        let mut empty_sec = node("section", "", 3, Some(12));
        empty_sec.actions = vec!["showContextMenu".into()];
        let mut btn = node("push button", "AI 搜索或提问 (Ctrl+F)", 3, Some(13));
        btn.actions = vec!["press".into(), "showContextMenu".into()];
        let mut s1 = node("static", "AI", 4, Some(14));
        s1.actions = vec!["clickAncestor".into(), "showContextMenu".into()];
        let mut s2 = node("static", "搜索或提问 (Ctrl+F)", 4, Some(15));
        s2.actions = vec!["clickAncestor".into()];
        let mut clickable_div = node("section", "", 3, Some(16));
        clickable_div.actions = vec!["click".into()];

        let projected = project_app_nodes(vec![
            node("frame", "App", 0, None),
            p1,
            p2,
            empty_sec,
            btn,
            s1,
            s2,
            clickable_div,
        ]);

        assert_eq!(
            projected
                .iter()
                .map(|n| (n.role.as_str(), n.name.as_deref(), n.depth, n.element_index))
                .collect::<Vec<_>>(),
            vec![
                ("frame", Some("App"), 0, None),
                ("push button", Some("AI 搜索或提问 (Ctrl+F)"), 1, Some(0)),
                ("section", None, 1, Some(1)),
            ]
        );
    }
}
