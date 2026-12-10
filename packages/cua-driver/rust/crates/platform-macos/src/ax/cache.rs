//! Native AX snapshots owned by element-token bindings. The per-target directory
//! holds weak references; only current tokens and resolved actions keep payloads
//! alive. Walked pointers transfer their extra CFRetain into CachedSnapshot.

use super::bindings::{
    kAXErrorInvalidUIElement, AXUIElementCopyAttributeValue, AXUIElementRef,
};
use super::tree::{walk_tree_with_context, AXNode, DEFAULT_MAX_DEPTH, DEFAULT_MAX_ELEMENTS};
use core_foundation::base::{CFRelease, CFRetain, CFTypeRef, TCFType};
use core_foundation::string::CFString;
use cua_driver_core::element_cache::ElementCacheCore;
use cua_driver_core::element_token::{ResolvedElement, SnapshotBinding};
use std::ptr;
use std::sync::{Arc, Weak};

/// An extra retain for an action that can outlive its resolved snapshot view.
pub struct RetainedElement(usize);

impl RetainedElement {
    /// The raw pointer, valid for as long as this guard is held.
    pub fn as_ptr(&self) -> usize {
        self.0
    }
}

// The raw AXUIElementRef is already shuttled across threads as a `usize` into
// `spawn_blocking`; wrapping it in a retain guard doesn't change that, and CF
// reference counting is thread-safe, so the guard is safe to Send.
unsafe impl Send for RetainedElement {}

impl Drop for RetainedElement {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe { CFRelease(self.0 as AXUIElementRef as CFTypeRef) };
        }
    }
}

/// Key for the element cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey {
    pub pid: i32,
    pub window_id: u32,
}

/// Structural identity signature used strictly for dual-unique live AX refetch
/// when a cached `AXUIElementRef` returns `kAXErrorInvalidUIElement` (-25202).
/// Deliberately excludes transient value/focus state while requiring exact
/// role + identifying metadata equality.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ElementRefetchSignature {
    pub role: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub identifier: Option<String>,
    pub help: Option<String>,
    pub in_web_content: bool,
}

impl ElementRefetchSignature {
    pub fn from_node(node: &AXNode) -> Self {
        Self {
            role: node.role.clone(),
            title: node.title.clone(),
            description: node.description.clone(),
            identifier: node.identifier.clone(),
            help: node.help.clone(),
            in_web_content: node.in_web_content,
        }
    }

    /// Never refetch anonymous unlabeled controls (e.g. unnamed Group/Button).
    pub fn has_identifying_anchor(&self) -> bool {
        [
            self.title.as_deref(),
            self.description.as_deref(),
            self.identifier.as_deref(),
            self.help.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|s| !s.trim().is_empty())
    }
}

/// Pure dual-unique refetch selector: succeeds ONLY when the target signature
/// carries a non-empty anchor, appears exactly once in `old_signatures`, and
/// appears exactly once in `fresh_signatures`.
pub fn select_unique_refetch_index(
    old_signatures: &[ElementRefetchSignature],
    target_index: usize,
    fresh_signatures: &[ElementRefetchSignature],
) -> Option<usize> {
    let target = old_signatures.get(target_index)?;
    if !target.has_identifying_anchor() {
        return None;
    }
    if old_signatures.iter().filter(|sig| *sig == target).count() != 1 {
        return None;
    }
    let mut matched: Option<usize> = None;
    for (idx, sig) in fresh_signatures.iter().enumerate() {
        if sig == target {
            if matched.is_some() {
                return None;
            }
            matched = Some(idx);
        }
    }
    matched
}

/// Cached snapshot for one (pid, window_id) pair.
pub struct CachedSnapshot {
    /// element_index → raw AXUIElementRef pointer (retained, as usize for Send).
    pub elements: Vec<usize>,
    /// Parallel signature table for strict dual-unique stale-pointer refetch.
    pub signatures: Vec<ElementRefetchSignature>,
}

impl Drop for CachedSnapshot {
    fn drop(&mut self) {
        // Release the extra CFRetain that walk_element added for each cached ptr.
        for ptr in &self.elements {
            if *ptr != 0 {
                unsafe { CFRelease(*ptr as AXUIElementRef as CFTypeRef) };
            }
        }
    }
}

/// Global element cache.
pub struct ElementCache {
    core: ElementCacheCore<CacheKey, Weak<CachedSnapshot>>,
}

impl ElementCache {
    pub fn new() -> Self {
        Self {
            core: ElementCacheCore::new(),
        }
    }

    /// Replace the snapshot for (pid, window_id) with the nodes from a fresh walk.
    pub fn update(&self, pid: i32, window_id: u32, nodes: &[AXNode]) -> u32 {
        self.publish(pid, window_id, Self::prepare(nodes))
    }

    pub fn prepare(nodes: &[AXNode]) -> Arc<CachedSnapshot> {
        let mut elements = Vec::new();
        let mut signatures = Vec::new();
        for n in nodes.iter().filter(|n| n.element_index.is_some()) {
            elements.push(n.element_ptr);
            signatures.push(ElementRefetchSignature::from_node(n));
        }
        Arc::new(CachedSnapshot {
            elements,
            signatures,
        })
    }

    pub fn publish(&self, pid: i32, window_id: u32, snapshot: Arc<CachedSnapshot>) -> u32 {
        self.publish_for_session(pid, window_id, snapshot, None)
    }

    pub fn publish_for_session(
        &self,
        pid: i32,
        window_id: u32,
        snapshot: Arc<CachedSnapshot>,
        session: Option<&str>,
    ) -> u32 {
        let id = cua_driver_core::element_token::global().register_snapshot_payload_for_session(
            pid,
            window_id,
            0..snapshot.elements.len(),
            snapshot.clone(),
            session,
        );
        self.core
            .insert(CacheKey { pid, window_id }, Arc::downgrade(&snapshot));
        id
    }

    /// Number of indexed elements for (pid, window_id), or 0 if not cached.
    pub fn element_count(&self, pid: i32, window_id: u32) -> usize {
        self.core
            .with_snapshot(&CacheKey { pid, window_id }, |s| {
                s.upgrade().map_or(0, |s| s.elements.len())
            })
            .unwrap_or(0)
    }

    pub fn clear_target(&self, pid: i32, window_id: u32) {
        cua_driver_core::element_token::global().clear_current_target(pid, window_id);
        self.core.remove(&CacheKey { pid, window_id });
    }
}

#[derive(Clone)]
pub struct BoundElementCache {
    binding: Option<SnapshotBinding>,
}

impl BoundElementCache {
    pub fn from_resolved(resolved: &ResolvedElement) -> Self {
        Self {
            binding: resolved.binding(),
        }
    }

    pub fn from_binding(binding: SnapshotBinding) -> Self {
        Self {
            binding: Some(binding),
        }
    }

    fn with_snapshot<R>(
        &self,
        key: &CacheKey,
        read: impl FnOnce(&CachedSnapshot) -> R,
    ) -> Option<R> {
        self.binding
            .as_ref()?
            .with_payload(key.pid as i32, key.window_id as u32, read)
    }

    /// Retain from this immutable snapshot, never from a newer window snapshot.
    pub fn get_element_retained(
        &self,
        pid: i32,
        window_id: u32,
        element_index: usize,
    ) -> Option<RetainedElement> {
        self.with_snapshot(&CacheKey { pid, window_id }, |s| {
            let ptr = s.elements.get(element_index).copied()?;
            if ptr != 0 {
                // The binding owns the snapshot throughout this retain.
                unsafe { CFRetain(ptr as AXUIElementRef as CFTypeRef) };
            }
            Some(RetainedElement(ptr))
        })
        .flatten()
    }

    /// Retain from the bound snapshot, and if the cached native `AXUIElementRef`
    /// is invalidated (`kAXErrorInvalidUIElement` / -25202), perform a read-only
    /// dual-unique refetch inside the exact same `(pid, window_id)` window without
    /// modifying the published snapshot or element ID namespace.
    ///
    /// If the cached pointer is still alive, or if the element is not uniquely
    /// identifiable in both the bound snapshot and the live window, returns the
    /// original `RetainedElement` unchanged (preserving fail-closed semantics).
    pub async fn get_element_retained_or_refetch(
        &self,
        pid: i32,
        window_id: u32,
        element_index: usize,
    ) -> Option<RetainedElement> {
        let (guard, unique_target_sig) =
            self.with_snapshot(&CacheKey { pid, window_id }, |s| {
                let ptr = s.elements.get(element_index).copied()?;
                if ptr != 0 {
                    unsafe { CFRetain(ptr as AXUIElementRef as CFTypeRef) };
                }
                let unique_sig = s
                    .signatures
                    .get(element_index)
                    .filter(|sig| {
                        sig.has_identifying_anchor()
                            && s.signatures.iter().filter(|cand| *cand == *sig).count() == 1
                    })
                    .cloned();
                Some((RetainedElement(ptr), unique_sig))
            })
            .flatten()?;

        let Some(target_sig) = unique_target_sig else {
            return Some(guard);
        };
        if guard.as_ptr() == 0 {
            return Some(guard);
        }

        tokio::task::spawn_blocking(move || {
            let role_key = CFString::new("AXRole");
            let mut val: CFTypeRef = ptr::null();
            let status = unsafe {
                AXUIElementCopyAttributeValue(
                    guard.as_ptr() as AXUIElementRef,
                    role_key.as_concrete_TypeRef(),
                    &mut val,
                )
            };
            if !val.is_null() {
                unsafe { CFRelease(val) };
            }
            if status != kAXErrorInvalidUIElement {
                return guard;
            }
            if crate::windows::resolve_window_owner(pid, window_id)
                != crate::windows::WindowOwner::SamePid
            {
                return guard;
            }
            // Read-only walk of the exact same window; never publishes to ElementCache
            // or ObservationLineage so the caller's displayed ID table stays untouched.
            let walk = walk_tree_with_context(
                pid,
                Some(window_id),
                None,
                DEFAULT_MAX_ELEMENTS,
                DEFAULT_MAX_DEPTH,
                true,
                None,
            );
            let fresh_snapshot = ElementCache::prepare(&walk.nodes);
            let mut matched_idx: Option<usize> = None;
            for (idx, sig) in fresh_snapshot.signatures.iter().enumerate() {
                if *sig == target_sig {
                    if matched_idx.is_some() {
                        // Ambiguous in live tree -> fail closed with original stale element.
                        return guard;
                    }
                    matched_idx = Some(idx);
                }
            }
            if let Some(fresh_idx) = matched_idx {
                if let Some(&fresh_ptr) = fresh_snapshot.elements.get(fresh_idx) {
                    if fresh_ptr != 0 {
                        unsafe { CFRetain(fresh_ptr as AXUIElementRef as CFTypeRef) };
                        return RetainedElement(fresh_ptr);
                    }
                }
            }
            guard
        })
        .await
        .ok()
    }
}

impl Default for ElementCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_foundation::base::{CFGetRetainCount, CFRetain, TCFType};
    use core_foundation::string::CFString;

    // An AXNode carrying a raw CFTypeRef pointer as if it were an element.
    // A long, dynamic string is heap-allocated (not a tagged-pointer CFString),
    // so CFGetRetainCount is reliable.
    fn node_with_ptr(ptr: usize) -> AXNode {
        AXNode {
            element_index: Some(0),
            role: String::new(),
            title: None,
            value: None,
            description: None,
            identifier: None,
            rich_text: None,
            url: None,
            title_ui_element: None,
            selectable: false,
            table_row: false,
            help: None,
            actions: Vec::new(),
            element_ptr: ptr,
            identity: None,
            depth: 0,
            parent_element_index: None,
            frame: None,
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: None,
            selected: None,
            in_web_content: false,
            focused: None,
            focusable_or_selectable: false,
        }
    }

    /// The crash this guards against: while a click holds an element pointer,
    /// a concurrent `get_window_state` replaces the snapshot and its `Drop`
    /// `CFRelease`s the element to zero — freeing it under the in-flight click
    /// (use-after-free → `EXC_BREAKPOINT` in `AXUIElementCopyActionNames`).
    /// `get_element_retained` takes an extra retain from the bound snapshot so
    /// the element outlives both snapshot replacement and the binding itself.
    #[test]
    fn retained_element_survives_concurrent_snapshot_replace() {
        let s = CFString::new("cua-driver-uaf-test-element-placeholder");
        let ptr = s.as_concrete_TypeRef() as usize;
        let base = unsafe { CFGetRetainCount(ptr as CFTypeRef) };

        // walk_element's contract: the producer retains before handing the ptr
        // to the cache, and CachedSnapshot::drop releases that retain.
        unsafe { CFRetain(ptr as CFTypeRef) };
        let cache = ElementCache::new();
        let sid = cache.update(721_500, 2, &[node_with_ptr(ptr)]);
        assert_eq!(
            unsafe { CFGetRetainCount(ptr as CFTypeRef) },
            base + 1,
            "cache owns one retain"
        );

        // Borrow the element out for an action.
        let (_, _, binding) = cua_driver_core::element_token::global()
            .resolve_bound(721_500, &cua_driver_core::element_token::token_for(sid, 0))
            .unwrap();
        let bound = BoundElementCache::from_binding(binding.unwrap());
        let guard = bound
            .get_element_retained(721_500, 2, 0)
            .expect("element is cached");
        assert_eq!(
            unsafe { CFGetRetainCount(ptr as CFTypeRef) },
            base + 2,
            "guard adds a retain"
        );

        // Concurrent get_window_state replaces the snapshot → old one dropped →
        // CFRelease of the cache's retain. The guard's retain must remain.
        drop(bound);
        cache.update(721_500, 2, &[]);
        assert_eq!(
            unsafe { CFGetRetainCount(ptr as CFTypeRef) },
            base + 1,
            "after the replace, only the guard's retain remains — the element is still ALIVE \
             (pre-fix this would drop to `base` and a real AX element with no other owner would be freed)"
        );

        drop(guard);
        assert_eq!(
            unsafe { CFGetRetainCount(ptr as CFTypeRef) },
            base,
            "guard drop releases its retain"
        );
    }

    #[test]
    fn prepared_and_resolved_snapshots_keep_their_native_identity() {
        let first = CFString::new("first-native-snapshot-object-with-a-heap-allocation");
        let second = CFString::new("second-native-snapshot-object-with-a-heap-allocation");
        let a = first.as_concrete_TypeRef() as usize;
        let b = second.as_concrete_TypeRef() as usize;
        let baseline = unsafe { CFGetRetainCount(a as CFTypeRef) };
        let pid = 721_501;
        let window = 721_502;
        unsafe {
            CFRetain(a as CFTypeRef);
            CFRetain(b as CFTypeRef);
        }
        let pending = ElementCache::prepare(&[node_with_ptr(a)]);
        let cache = ElementCache::new();
        let sid_b = cache.update(pid, window, &[node_with_ptr(b)]);
        let sid_a = cache.publish(pid, window, pending);
        let registry = cua_driver_core::element_token::global();
        assert!(registry
            .resolve(pid, &cua_driver_core::element_token::token_for(sid_b, 0))
            .is_err());
        let (_, _, binding) = registry
            .resolve_bound(pid, &cua_driver_core::element_token::token_for(sid_a, 0))
            .unwrap();
        let bound = BoundElementCache::from_binding(binding.unwrap());
        cache.update(pid, window, &[]);
        let element = bound.get_element_retained(pid, window, 0).unwrap();
        assert_eq!(element.as_ptr(), a);
        assert!(bound.get_element_retained(pid, window + 1, 0).is_none());
        registry.clear_target(pid, window);
        drop(element);
        assert_eq!(unsafe { CFGetRetainCount(a as CFTypeRef) }, baseline + 1);
        drop(bound);
        assert_eq!(unsafe { CFGetRetainCount(a as CFTypeRef) }, baseline);

        unsafe {
            CFRetain(a as CFTypeRef);
        }
        let cancelled = ElementCache::prepare(&[node_with_ptr(a)]);
        drop(cancelled);
        assert_eq!(unsafe { CFGetRetainCount(a as CFTypeRef) }, baseline);
    }

    #[test]
    fn clearing_unresolved_target_revokes_token_and_releases_native_payload() {
        let value = CFString::new("unresolved-window-owned-native-object-heap-allocation");
        let ptr = value.as_concrete_TypeRef() as usize;
        let baseline = unsafe { CFGetRetainCount(ptr as CFTypeRef) };
        let pid = 721_504;
        let cache = ElementCache::new();
        unsafe { CFRetain(ptr as CFTypeRef) };
        let sid = cache.update(pid, 7, &[node_with_ptr(ptr)]);
        let registry = cua_driver_core::element_token::global();
        let token = cua_driver_core::element_token::token_for(sid, 0);
        assert!(registry.resolve(pid, &token).is_ok());
        cache.clear_target(pid, 7);
        assert!(registry.resolve(pid, &token).is_err());
        assert_eq!(cache.element_count(pid, 7), 0);
        assert_eq!(unsafe { CFGetRetainCount(ptr as CFTypeRef) }, baseline);
    }

    #[test]
    fn missing_index_returns_none() {
        let cache = ElementCache::new();
        let bound = BoundElementCache::from_resolved(&ResolvedElement::None);
        assert!(bound.get_element_retained(721_503, 2, 0).is_none());
        cache.update(721_503, 2, &[]);
        assert!(bound.get_element_retained(721_503, 2, 5).is_none());
    }

    #[test]
    fn dual_unique_refetch_requires_anchor_and_uniqueness_in_both_snapshots() {
        let sig = |role: &str, title: Option<&str>| ElementRefetchSignature {
            role: role.into(),
            title: title.map(str::to_owned),
            description: None,
            identifier: None,
            help: None,
            in_web_content: true,
        };
        let old = vec![
            sig("AXTextField", Some("搜索商品")),
            sig("AXButton", Some("删除")),
            sig("AXButton", Some("删除")),
            sig("AXButton", None),
        ];
        // Unique in both old and fresh -> resolves to new shifted index.
        let fresh_ok = vec![
            sig("AXButton", Some("导出")),
            sig("AXTextField", Some("搜索商品")),
        ];
        assert_eq!(select_unique_refetch_index(&old, 0, &fresh_ok), Some(1));
        // Duplicate in old snapshot -> refused even if unique in fresh.
        let fresh_single_del = vec![sig("AXButton", Some("删除"))];
        assert_eq!(select_unique_refetch_index(&old, 1, &fresh_single_del), None);
        // Anonymous control (no anchor) -> always refused.
        let fresh_anon = vec![sig("AXButton", None)];
        assert_eq!(select_unique_refetch_index(&old, 3, &fresh_anon), None);
        // Ambiguous in fresh snapshot -> refused.
        let fresh_dup = vec![
            sig("AXTextField", Some("搜索商品")),
            sig("AXTextField", Some("搜索商品")),
        ];
        assert_eq!(select_unique_refetch_index(&old, 0, &fresh_dup), None);
        // Missing from fresh snapshot -> refused.
        assert_eq!(select_unique_refetch_index(&old, 0, &fresh_single_del), None);
    }
}
