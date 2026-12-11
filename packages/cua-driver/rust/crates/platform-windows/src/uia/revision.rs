use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use cua_driver_core::observation_revision::{
    CapturedNode, FullResyncReason, ObservationLineage, ObservationRevisionRequest,
    ObservationRevisionResult, ObservationSessionIdentity,
};

use super::{format_app_revision_body, format_revision_body, UiaBackend, UiaNode, UiaTreeResult};

const RETAINED_REVISIONS: usize = 8;
const MAX_LINEAGES: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RevisionKey {
    session: ObservationSessionIdentity,
    pid: u32,
    hwnd: u64,
    max_elements: usize,
    max_depth: usize,
    bounded: bool,
    serializer_version: String,
    projection_version: String,
}

struct WindowsLineage {
    revision: ObservationLineage<u64>,
    /// Maps each unique cached UIA `RuntimeId` (`Vec<i32>`) from the previous
    /// observation to its stable internal identity. Reconciled locally via
    /// direct slice equality instead of per-node `CompareElements` COM RPCs.
    identities: HashMap<Vec<i32>, u64>,
    next_native_identity: u64,
}

impl WindowsLineage {
    fn new(lineage_id: String, app_context: bool) -> Result<Self, String> {
        Ok(Self {
            revision: ObservationLineage::new(lineage_id, RETAINED_REVISIONS)
                .map(|lineage| {
                    if app_context {
                        lineage.for_app()
                    } else {
                        lineage
                    }
                })
                .map_err(|error| error.to_string())?,
            identities: HashMap::new(),
            next_native_identity: 0,
        })
    }
}

struct WindowsLineageEntry {
    lineage_id: String,
    state: Arc<Mutex<WindowsLineage>>,
}

impl WindowsLineageEntry {
    fn new(app_context: bool) -> Result<Self, String> {
        let lineage_id = format!("l_{}", uuid::Uuid::new_v4().simple());
        Ok(Self {
            state: Arc::new(Mutex::new(WindowsLineage::new(
                lineage_id.clone(),
                app_context,
            )?)),
            lineage_id,
        })
    }
}

#[derive(Default)]
struct RevisionStore {
    lineages: HashMap<RevisionKey, WindowsLineageEntry>,
    lru: VecDeque<RevisionKey>,
}

impl RevisionStore {
    fn touch(&mut self, key: &RevisionKey) {
        self.lru.retain(|candidate| candidate != key);
        self.lru.push_back(key.clone());
    }

    fn ensure_capacity(&mut self) {
        while self.lineages.len() >= MAX_LINEAGES {
            let Some(key) = self.lru.pop_front() else {
                break;
            };
            self.remove(&key);
        }
    }

    fn remove(&mut self, key: &RevisionKey) {
        self.lru.retain(|candidate| candidate != key);
        if let Some(lineage) = self.lineages.remove(key) {
            cua_driver_core::observation_revision::revision_tokens()
                .clear_lineage(&lineage.lineage_id);
        }
    }

    fn remove_if_current(&mut self, key: &RevisionKey, state: &Arc<Mutex<WindowsLineage>>) {
        if self
            .lineages
            .get(key)
            .is_some_and(|entry| Arc::ptr_eq(&entry.state, state))
        {
            self.remove(key);
        }
    }
}

pub struct WindowsObservationRevisions {
    store: Mutex<RevisionStore>,
}

impl WindowsObservationRevisions {
    pub fn new() -> Self {
        Self {
            store: Mutex::new(RevisionStore::default()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn observe(
        &self,
        session: ObservationSessionIdentity,
        pid: u32,
        hwnd: u64,
        max_elements: usize,
        max_depth: usize,
        tree: &UiaTreeResult,
        request: &ObservationRevisionRequest,
    ) -> Result<ObservationRevisionResult, String> {
        let key = RevisionKey {
            session,
            pid,
            hwnd,
            max_elements,
            max_depth,
            bounded: tree.truncated,
            serializer_version: request.serializer_version.clone(),
            projection_version: request.projection_version.clone(),
        };

        self.store.lock().unwrap().remove(&RevisionKey {
            bounded: !key.bounded,
            ..key.clone()
        });
        if tree.backend == UiaBackend::Msaa {
            self.store.lock().unwrap().remove(&key);
            return transient_full(&tree.nodes, FullResyncReason::UnsupportedBackend, request);
        }
        if !tree.read_complete() {
            self.store.lock().unwrap().remove(&key);
            return transient_full(&tree.nodes, FullResyncReason::CaptureIncomplete, request);
        }

        // Only nodes backed by a live UIA element pointer participate in
        // RuntimeId identity continuity; detached display-only nodes receive
        // fresh local identities.
        let runtime_ids = tree
            .nodes
            .iter()
            .map(|node| {
                if node.element_ptr == 0 {
                    None
                } else {
                    node.runtime_id
                        .as_ref()
                        .filter(|rid| !rid.is_empty())
                        .cloned()
                }
            })
            .collect::<Vec<_>>();
        let runtime_id_counts = runtime_id_counts(&runtime_ids);

        let lineage_state = {
            let mut store = self.store.lock().unwrap();
            if !store.lineages.contains_key(&key) {
                store.ensure_capacity();
                store.lineages.insert(
                    key.clone(),
                    WindowsLineageEntry::new(
                        request.projection_version
                            == cua_driver_core::observation_revision::APP_ACCESSIBILITY_PROJECTION_VERSION,
                    )?,
                );
            }
            store.touch(&key);
            store
                .lineages
                .get(&key)
                .expect("inserted above")
                .state
                .clone()
        };
        let mut lineage = lineage_state.lock().unwrap();

        let previous = std::mem::take(&mut lineage.identities);
        let stable_ids =
            reconcile_runtime_ids(&previous, &runtime_ids, &mut lineage.next_native_identity);

        let captured = tree
            .nodes
            .iter()
            .zip(stable_ids.iter().copied())
            .map(|(node, identity)| CapturedNode {
                identity,
                depth: node.depth,
                body: if request.projection_version
                    == cua_driver_core::observation_revision::APP_ACCESSIBILITY_PROJECTION_VERSION
                {
                    format_app_revision_body(node)
                } else {
                    format_revision_body(node)
                },
                actionable_index: node.element_index,
            })
            .collect::<Vec<_>>();
        let forced_reason =
            cua_driver_core::observation_revision::requested_format_resync_reason(request)
                .or_else(|| request.force_full.then_some(FullResyncReason::Requested));
        let observed = if tree.truncated {
            lineage.revision.observe_bounded(
                captured,
                request.base_revision_id.as_deref(),
                forced_reason,
            )
        } else {
            lineage.revision.observe_with_reason(
                captured,
                request.base_revision_id.as_deref(),
                forced_reason,
            )
        };
        let result = match observed {
            Ok(result) => result,
            Err(error) => {
                lineage.identities = previous;
                drop(lineage);
                self.store
                    .lock()
                    .unwrap()
                    .remove_if_current(&key, &lineage_state);
                return Err(error.to_string());
            }
        };

        let mut next_identities = HashMap::with_capacity(tree.nodes.len());
        for (runtime_id, stable_id) in runtime_ids.into_iter().zip(stable_ids) {
            let Some(runtime_id) = runtime_id else {
                continue;
            };
            if runtime_id_counts.get(&runtime_id) != Some(&1) {
                continue;
            }
            next_identities.insert(runtime_id, stable_id);
        }
        lineage.identities = next_identities;
        drop(lineage);
        let still_current = {
            let mut store = self.store.lock().unwrap();
            let current = store
                .lineages
                .get(&key)
                .is_some_and(|entry| Arc::ptr_eq(&entry.state, &lineage_state));
            if current {
                store.touch(&key);
            }
            current
        };
        if !still_current {
            return transient_full(&tree.nodes, FullResyncReason::ProviderInvalidated, request);
        }
        Ok(result)
    }

    pub fn pin(
        &self,
        session: &ObservationSessionIdentity,
        revision: &ObservationRevisionResult,
    ) -> bool {
        let store = self.store.lock().unwrap();
        let Some(entry) = store.lineages.iter().find_map(|(key, entry)| {
            (&key.session == session && entry.lineage_id == revision.lineage_id).then_some(entry)
        }) else {
            return false;
        };
        let state = entry.state.clone();
        drop(store);
        let pinned = state.lock().unwrap().revision.pin(&revision.revision_id);
        pinned
    }

    pub fn clear_session(&self, session_id: &str) {
        self.clear_where(|key| key.session.session_id == session_id);
    }

    pub fn clear_runtime(&self, runtime_scope: &str) {
        self.clear_where(|key| key.session.runtime_scope == runtime_scope);
    }

    pub fn clear_target(&self, pid: u32, hwnd: u64) {
        self.clear_where(|key| key.pid == pid && key.hwnd == hwnd);
    }

    fn clear_where(&self, predicate: impl Fn(&RevisionKey) -> bool) {
        let mut store = self.store.lock().unwrap();
        let keys = store
            .lineages
            .keys()
            .filter(|key| predicate(key))
            .cloned()
            .collect::<Vec<_>>();
        for key in keys {
            store.remove(&key);
        }
    }
}

impl Default for WindowsObservationRevisions {
    fn default() -> Self {
        Self::new()
    }
}

fn transient_full(
    nodes: &[UiaNode],
    reason: FullResyncReason,
    request: &ObservationRevisionRequest,
) -> Result<ObservationRevisionResult, String> {
    let captured = nodes
        .iter()
        .enumerate()
        .map(|(identity, node)| CapturedNode {
            identity,
            depth: node.depth,
            body: if request.projection_version
                == cua_driver_core::observation_revision::APP_ACCESSIBILITY_PROJECTION_VERSION
            {
                format_app_revision_body(node)
            } else {
                format_revision_body(node)
            },
            actionable_index: node.element_index,
        })
        .collect::<Vec<_>>();
    let mut lineage = ObservationLineage::new(
        format!("l_{}", uuid::Uuid::new_v4().simple()),
        RETAINED_REVISIONS,
    )
    .map_err(|error| error.to_string())?;
    if request.projection_version
        == cua_driver_core::observation_revision::APP_ACCESSIBILITY_PROJECTION_VERSION
    {
        lineage = lineage.for_app();
    }
    lineage
        .observe_unretained_full(captured, reason)
        .map_err(|error| error.to_string())
}

fn runtime_id_counts(runtime_ids: &[Option<Vec<i32>>]) -> HashMap<Vec<i32>, usize> {
    let mut counts = HashMap::new();
    for runtime_id in runtime_ids.iter().flatten() {
        *counts.entry(runtime_id.clone()).or_insert(0) += 1;
    }
    counts
}

/// Match current nodes' cached `RuntimeId`s against the previous observation's
/// `RuntimeId -> stable_id` map using direct local slice equality.
///
/// Any missing, empty, or duplicated `RuntimeId` receives a fresh local
/// identity so `ObservationLineage` never encounters duplicate identities.
fn reconcile_runtime_ids(
    previous: &HashMap<Vec<i32>, u64>,
    current: &[Option<Vec<i32>>],
    next_identity: &mut u64,
) -> Vec<u64> {
    let counts = runtime_id_counts(current);
    current
        .iter()
        .map(|runtime_id| {
            if let Some(runtime_id) = runtime_id {
                if !runtime_id.is_empty() && counts.get(runtime_id) == Some(&1) {
                    if let Some(&stable_id) = previous.get(runtime_id) {
                        return stable_id;
                    }
                }
            }
            let stable_id = *next_identity;
            *next_identity += 1;
            stable_id
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::observation_revision::{
        ObservationMode, ACCESSIBILITY_SERIALIZER_VERSION, APP_ACCESSIBILITY_PROJECTION_VERSION,
    };

    #[test]
    fn only_budget_truncation_is_a_complete_read() {
        let mut tree = UiaTreeResult {
            tree_markdown: String::new(),
            nodes: vec![],
            backend: UiaBackend::Uia,
            complete: false,
            truncated: true,
            incomplete_notes: vec!["uia_max_elements_reached".into()],
        };
        assert!(tree.read_complete());
        tree.incomplete_notes = vec!["uia_walk_budget_exceeded".into()];
        assert!(tree.read_complete());
        tree.incomplete_notes.push("provider_unresponsive".into());
        assert!(!tree.read_complete());
        tree.incomplete_notes.clear();
        assert!(!tree.read_complete());
    }

    #[test]
    fn incomplete_capture_evicts_the_current_lineage() {
        let revisions = WindowsObservationRevisions::new();
        let session = ObservationSessionIdentity {
            runtime_scope: "runtime".into(),
            session_id: "session".into(),
            transport_session_id: "transport".into(),
        };
        let request = ObservationRevisionRequest {
            version: 1,
            serializer_version: "serializer".into(),
            projection_version: "projection".into(),
            base_revision_id: None,
            force_full: false,
            pin: false,
        };
        let key = RevisionKey {
            session: session.clone(),
            pid: 42,
            hwnd: 7,
            max_elements: 100,
            max_depth: 10,
            bounded: false,
            serializer_version: request.serializer_version.clone(),
            projection_version: request.projection_version.clone(),
        };
        {
            let mut store = revisions.store.lock().unwrap();
            store
                .lineages
                .insert(key.clone(), WindowsLineageEntry::new(false).unwrap());
            store.touch(&key);
        }
        let tree = UiaTreeResult {
            tree_markdown: "button".into(),
            nodes: vec![UiaNode {
                element_index: Some(0),
                control_type: "Button".into(),
                name: Some("Retry".into()),
                automation_id: Some("retry".into()),
                actions: vec!["invoke".into()],
                runtime_id: Some(vec![1]),
                enabled: Some(true),
                ..Default::default()
            }],
            backend: UiaBackend::Uia,
            complete: false,
            truncated: false,
            incomplete_notes: vec!["provider timed out".into()],
        };

        let result = revisions
            .observe(session, 42, 7, 100, 10, &tree, &request)
            .unwrap();

        assert_eq!(
            result.full_resync_reason,
            Some(FullResyncReason::CaptureIncomplete)
        );
        assert!(!result.stable_element_ids);
        assert!(!revisions.store.lock().unwrap().lineages.contains_key(&key));
    }

    #[test]
    fn local_runtime_id_equality_reuses_existing_identities_without_com() {
        let previous = HashMap::from([(vec![42, 1001, 2], 9)]);
        let mut next = 10;
        let same = reconcile_runtime_ids(&previous, &[Some(vec![42, 1001, 2])], &mut next);
        assert_eq!(same, vec![9]);
        assert_eq!(next, 10);

        let different = reconcile_runtime_ids(&previous, &[Some(vec![42, 1001, 3])], &mut next);
        assert_eq!(different, vec![10]);
        assert_eq!(next, 11);
    }

    #[test]
    fn insertion_and_reorder_keep_matching_runtime_ids() {
        let previous = HashMap::from([(vec![1], 4), (vec![2], 5)]);
        let mut next = 6;
        let identities = reconcile_runtime_ids(
            &previous,
            &[Some(vec![2]), Some(vec![3]), Some(vec![1])],
            &mut next,
        );
        assert_eq!(identities, vec![5, 6, 4]);
        assert_eq!(next, 7);
    }

    #[test]
    fn unavailable_empty_or_ambiguous_runtime_ids_are_replaced_locally() {
        let previous = HashMap::from([(vec![1], 4), (vec![2], 5)]);
        let mut next = 6;
        assert_eq!(
            reconcile_runtime_ids(
                &previous,
                &[
                    Some(vec![1]),
                    None,
                    Some(vec![]),
                    Some(vec![1]),
                    Some(vec![2]),
                ],
                &mut next,
            ),
            vec![6, 7, 8, 9, 5]
        );
        assert_eq!(next, 10);
    }

    #[test]
    fn observe_reconciles_runtime_ids_and_emits_no_change_and_diff() {
        let revisions = WindowsObservationRevisions::new();
        let session = ObservationSessionIdentity {
            runtime_scope: "runtime".into(),
            session_id: "session".into(),
            transport_session_id: "transport".into(),
        };
        let make_tree = |focused: bool, expanded: Option<bool>| UiaTreeResult {
            tree_markdown: String::new(),
            nodes: vec![
                UiaNode {
                    control_type: "Window".into(),
                    name: Some("App".into()),
                    runtime_id: Some(vec![42, 1]),
                    element_ptr: 1,
                    depth: 0,
                    ..Default::default()
                },
                UiaNode {
                    element_index: Some(0),
                    control_type: "Button".into(),
                    name: Some("?".into()),
                    full_description: Some("Help".into()),
                    help_text: Some("Help".into()),
                    actions: vec!["invoke".into()],
                    runtime_id: Some(vec![42, 2]),
                    enabled: Some(true),
                    focused: Some(focused),
                    expanded,
                    element_ptr: 2,
                    depth: 1,
                    ..Default::default()
                },
            ],
            backend: UiaBackend::Uia,
            complete: true,
            truncated: false,
            incomplete_notes: vec![],
        };

        let req1 = ObservationRevisionRequest {
            version: 1,
            serializer_version: ACCESSIBILITY_SERIALIZER_VERSION.into(),
            projection_version: APP_ACCESSIBILITY_PROJECTION_VERSION.into(),
            base_revision_id: None,
            force_full: false,
            pin: false,
        };
        let rev1 = revisions
            .observe(session.clone(), 42, 7, 5000, 25, &make_tree(false, None), &req1)
            .unwrap();
        assert_eq!(rev1.mode, ObservationMode::Full);
        assert!(rev1.stable_element_ids);
        assert_eq!(rev1.nodes[0].element_id, 0);
        assert_eq!(rev1.nodes[1].element_id, 1);
        assert_eq!(rev1.nodes[1].body, r#"Button "?" desc="Help""#);

        let req2 = ObservationRevisionRequest {
            base_revision_id: Some(rev1.revision_id.clone()),
            ..req1.clone()
        };
        let rev2 = revisions
            .observe(session.clone(), 42, 7, 5000, 25, &make_tree(false, None), &req2)
            .unwrap();
        assert_eq!(rev2.mode, ObservationMode::NoChange);
        assert_eq!(rev2.nodes[1].element_id, 1);

        let req3 = ObservationRevisionRequest {
            base_revision_id: Some(rev2.revision_id.clone()),
            ..req1
        };
        let rev3 = revisions
            .observe(
                session,
                42,
                7,
                5000,
                25,
                &make_tree(true, Some(true)),
                &req3,
            )
            .unwrap();
        assert_ne!(rev3.mode, ObservationMode::NoChange);
        assert_eq!(rev3.nodes[1].element_id, 1);
        assert!(rev3.nodes[1].body.contains("focused"));
        assert!(rev3.nodes[1].body.contains("expanded"));
    }
}
