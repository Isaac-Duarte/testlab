//! Per-machine monotonic accessibility-tree epoch store and `ref_id` resolution.
//!
//! Stores a bounded LRU cache of `(machine_id, epoch) -> HashMap<ref_id, ElementBounds>` so
//! `guest_mouse` and `guest_act` can target short `e1`/`e2` refs safely and fail fast with
//! `409 Conflict` (`"stale_ref"`) whenever a snapshot is superseded or invalidated on stop,
//! revert, reboot, or HITL resume.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use lab_core::{LabError, LabResult, UiElement};
use uuid::Uuid;

/// Maximum distinct machines tracked in the in-memory UI epoch store before evicting LRU entries.
const MAX_TRACKED_MACHINES: usize = 256;

/// Cached bounding box and click center for one UI element ref in physical framebuffer pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElementBounds {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub center_x: i32,
    pub center_y: i32,
}

impl ElementBounds {
    /// Extract bounds from a [`UiElement`].
    #[must_use]
    pub const fn from_element(el: &UiElement) -> Self {
        Self {
            x: el.x,
            y: el.y,
            width: el.width,
            height: el.height,
            center_x: el.center_x,
            center_y: el.center_y,
        }
    }

    /// Convert click center into non-negative `(u32, u32)` pixel coordinates.
    pub fn click_point(self) -> LabResult<(u32, u32)> {
        if self.center_x < 0 || self.center_y < 0 {
            return Err(LabError::conflict(
                format!(
                    "stale_ref: element center ({}, {}) is outside the primary display",
                    self.center_x, self.center_y
                ),
                Some(
                    "Focus or move the window onto the primary display and call guest_ui_tree again.",
                ),
            ));
        }
        Ok((self.center_x as u32, self.center_y as u32))
    }
}

#[derive(Debug, Default)]
struct MachineEpochEntry {
    epoch: u64,
    refs: HashMap<String, ElementBounds>,
}

#[derive(Debug, Default)]
struct EpochInner {
    entries: HashMap<Uuid, MachineEpochEntry>,
    lru: VecDeque<Uuid>,
}

impl EpochInner {
    fn touch(&mut self, machine_id: Uuid) {
        if let Some(pos) = self.lru.iter().position(|&id| id == machine_id) {
            self.lru.remove(pos);
        }
        self.lru.push_back(machine_id);
        while self.entries.len() > MAX_TRACKED_MACHINES {
            if let Some(oldest) = self.lru.pop_front() {
                if oldest == machine_id {
                    self.lru.push_back(oldest);
                    break;
                }
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

/// Bounded per-machine UI-tree epoch store owned by [`crate::state::AppState`].
#[derive(Debug, Default)]
pub struct UiEpochStore {
    inner: Mutex<EpochInner>,
}

impl UiEpochStore {
    /// Advance `machine_id`'s monotonic epoch, store `refs` for the new epoch, and return it.
    pub fn record_snapshot(&self, machine_id: Uuid, refs: HashMap<String, ElementBounds>) -> u64 {
        let mut inner = crate::lock_unpoison(&self.inner);
        let entry = inner.entries.entry(machine_id).or_default();
        entry.epoch = entry.epoch.saturating_add(1);
        entry.refs = refs;
        let epoch = entry.epoch;
        inner.touch(machine_id);
        epoch
    }

    /// Invalidate all refs for `machine_id` (e.g. on stop, revert, reboot, or HITL resume) by
    /// advancing the monotonic epoch and clearing cached refs when tracked.
    ///
    /// Does not insert an entry for machines that have never recorded a UI tree snapshot, so
    /// stopping/deleting non-CUA machines cannot evict active CUA agents from the bounded LRU.
    pub fn invalidate(&self, machine_id: Uuid) -> u64 {
        let mut inner = crate::lock_unpoison(&self.inner);
        let Some(entry) = inner.entries.get_mut(&machine_id) else {
            return 0;
        };
        entry.epoch = entry.epoch.saturating_add(1);
        entry.refs.clear();
        let epoch = entry.epoch;
        inner.touch(machine_id);
        epoch
    }

    /// Return the current epoch for `machine_id` (`0` if no snapshot has been recorded yet).
    pub fn current_epoch(&self, machine_id: Uuid) -> u64 {
        let inner = crate::lock_unpoison(&self.inner);
        inner.entries.get(&machine_id).map_or(0, |e| e.epoch)
    }

    /// Resolve `target_ref` at `epoch` for `machine_id`.
    ///
    /// Returns `409 Conflict` (`LabError::Conflict`) with `"stale_ref"` in the error message
    /// whenever `epoch` is missing, does not match the machine's current epoch, or `target_ref`
    /// does not exist in that snapshot.
    pub fn resolve(
        &self,
        machine_id: Uuid,
        epoch: Option<u64>,
        target_ref: &str,
    ) -> LabResult<ElementBounds> {
        let trimmed = target_ref.trim();
        if trimmed.is_empty() {
            return Err(LabError::invalid(
                "target_ref must not be empty",
                Some("Pass an element ref_id from guest_ui_tree (e.g. \"e1\")."),
            )
            .on_field("target_ref"));
        }
        let Some(req_epoch) = epoch else {
            return Err(LabError::conflict(
                format!(
                    "stale_ref: target_ref '{trimmed}' requires a matching epoch from guest_ui_tree"
                ),
                Some("Call guest_ui_tree and pass both target_ref and epoch."),
            ));
        };
        let inner = crate::lock_unpoison(&self.inner);
        let Some(entry) = inner.entries.get(&machine_id) else {
            return Err(LabError::conflict(
                format!(
                    "stale_ref: no UI tree snapshot recorded for this machine (requested epoch {req_epoch}, ref '{trimmed}')"
                ),
                Some("Call guest_ui_tree first to obtain a fresh epoch and element ref."),
            ));
        };
        if entry.epoch != req_epoch {
            return Err(LabError::conflict(
                format!(
                    "stale_ref: UI tree epoch {req_epoch} is stale (current epoch is {})",
                    entry.epoch
                ),
                Some("Call guest_ui_tree again to refresh element refs and epoch."),
            ));
        }
        entry.refs.get(trimmed).copied().ok_or_else(|| {
            LabError::conflict(
                format!(
                    "stale_ref: element ref '{trimmed}' was not found in UI tree epoch {req_epoch}"
                ),
                Some(
                    "Call guest_ui_tree again and pick an active ref_id from the latest response.",
                ),
            )
        })
    }
}

/// Assign sequential short `ref_id`s (`"e1"`, `"e2"`, …) recursively across `elements` and return
/// the corresponding lookup map for [`UiEpochStore::record_snapshot`].
pub(crate) fn assign_refs(elements: &mut [UiElement]) -> HashMap<String, ElementBounds> {
    let mut map = HashMap::new();
    let mut next_id = 1u32;
    assign_refs_rec(elements, &mut next_id, &mut map);
    map
}

fn assign_refs_rec(
    elements: &mut [UiElement],
    next_id: &mut u32,
    map: &mut HashMap<String, ElementBounds>,
) {
    for el in elements {
        let ref_id = format!("e{}", *next_id);
        *next_id = next_id.saturating_add(1);
        map.insert(ref_id.clone(), ElementBounds::from_element(el));
        el.ref_id = Some(ref_id);
        if !el.children.is_empty() {
            assign_refs_rec(&mut el.children, next_id, map);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_el(name: &str, cx: i32, cy: i32) -> UiElement {
        UiElement {
            ref_id: None,
            name: name.into(),
            control_type: "Button".into(),
            automation_id: None,
            value: None,
            x: cx - 20,
            y: cy - 10,
            width: 40,
            height: 20,
            center_x: cx,
            center_y: cy,
            enabled: true,
            focused: false,
            checked: None,
            selected: None,
            expanded: None,
            children: Vec::new(),
        }
    }

    #[test]
    fn assign_refs_and_resolve_enforces_epoch_and_invalidation() {
        let store = UiEpochStore::default();
        let mid = Uuid::new_v4();

        let mut parent = sample_el("Toolbar", 100, 50);
        parent.children.push(sample_el("Save", 120, 50));
        let mut tree = vec![parent, sample_el("OK", 300, 200)];

        let refs = assign_refs(&mut tree);
        assert_eq!(tree[0].ref_id.as_deref(), Some("e1"));
        assert_eq!(tree[0].children[0].ref_id.as_deref(), Some("e2"));
        assert_eq!(tree[1].ref_id.as_deref(), Some("e3"));

        let epoch1 = store.record_snapshot(mid, refs);
        assert_eq!(epoch1, 1);

        let b = store.resolve(mid, Some(epoch1), "e2").unwrap();
        assert_eq!(b.click_point().unwrap(), (120, 50));

        // Missing epoch -> 409 Conflict with "stale_ref".
        let err = store.resolve(mid, None, "e2").unwrap_err();
        assert_eq!(err.code(), "conflict");
        assert!(err.to_string().contains("stale_ref"), "{err}");

        // Unknown ref -> 409 Conflict with "stale_ref".
        let err = store.resolve(mid, Some(epoch1), "e99").unwrap_err();
        assert_eq!(err.code(), "conflict");
        assert!(err.to_string().contains("stale_ref"), "{err}");

        // New snapshot supersedes epoch1.
        let epoch2 = store.record_snapshot(mid, HashMap::new());
        assert_eq!(epoch2, 2);
        let err = store.resolve(mid, Some(epoch1), "e2").unwrap_err();
        assert_eq!(err.code(), "conflict");
        assert!(err.to_string().contains("stale_ref"), "{err}");

        // Invalidate bumps epoch and clears refs.
        let epoch3 = store.invalidate(mid);
        assert_eq!(epoch3, 3);
        assert_eq!(store.current_epoch(mid), 3);
        assert!(store.resolve(mid, Some(epoch2), "e1").is_err());

        // Invalidating > MAX_TRACKED_MACHINES unrelated non-CUA machines must not evict `mid`.
        let refs_active = assign_refs(&mut tree);
        let active_epoch = store.record_snapshot(mid, refs_active);
        for _ in 0..300 {
            assert_eq!(store.invalidate(Uuid::new_v4()), 0);
        }
        assert!(store.resolve(mid, Some(active_epoch), "e1").is_ok());
    }
}
