//! Cohesive QMP HID input sequencing, per-VM held-input tracking with RAII safety, and
//! display geometry caching for [`crate::LibvirtProvider`].
//!
//! Submodules:
//! - [`qmp_key`]: Linux evdev to QEMU `QKeyCode` mapping and split key-down/key-up QMP builders.
//! - [`qmp_mouse`]: USB tablet absolute move, button, horizontal/vertical scroll, and drag QMP
//!   builders.

pub mod qmp_key;
pub mod qmp_mouse;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use lab_core::{
    DisplayGeometry, KeyAction, KeyChordStep, LabError, LabResult, MouseButton, MouseInputEvent,
    MouseStep,
};

use crate::connection::{Inner, is_active, join_err, lookup_for_with_facts};
use crate::guard::{Access, DomainClass};

/// Default key hold dwell for [`KeyAction::Press`] steps in a QMP key sequence.
pub const DEFAULT_KEY_HOLD: Duration = Duration::from_millis(25);

/// Safety auto-release timeout for keys or mouse buttons intentionally left held down via
/// [`KeyAction::Down`] or `MouseDown`, preventing stuck modifiers if a caller disconnects.
pub const DEFAULT_HELD_INPUT_TIMEOUT: Duration = Duration::from_secs(60);

/// Per-VM cached display geometry (`width`, `height`, logical dimensions, scale factor).
#[derive(Debug, Default)]
pub struct DisplayGeometryCache {
    entries: Mutex<HashMap<String, DisplayGeometry>>,
}

impl DisplayGeometryCache {
    /// Create an empty display geometry cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up cached display geometry for `vm`.
    pub fn get(&self, vm: &str) -> Option<DisplayGeometry> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(vm)
            .copied()
    }

    /// Insert or update cached display geometry for `vm` (ignores zero dimensions).
    pub fn insert(&self, vm: &str, geom: DisplayGeometry) {
        if geom.width == 0 || geom.height == 0 {
            return;
        }
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(vm.to_owned(), geom);
    }

    /// Update cached display geometry from physical `(width, height)` pixel dimensions.
    pub fn insert_physical(&self, vm: &str, width: u32, height: u32) {
        self.insert(vm, DisplayGeometry::from_physical(width, height));
    }

    /// Invalidate cached display geometry for `vm` (on stop, hibernate, reboot, delete, revert,
    /// resize, or start).
    pub fn invalidate(&self, vm: &str) {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(vm);
    }
}

/// Abstract QMP `input-send-event` sink so sequencing and RAII release logic can be unit-tested
/// deterministically without a live libvirt daemon.
#[async_trait]
pub(crate) trait QmpInputSink: Send + Sync {
    /// Verify `vm` is owned by this instance (`DomainClass::Ours`) and currently running.
    async fn verify_running_ours(&self, vm: &str) -> LabResult<()>;

    /// Verify `vm` is owned by this instance (`DomainClass::Ours`) and return whether it is
    /// currently running (`Ok(false)` when stopped/hibernated).
    async fn verify_ours_and_active(&self, vm: &str) -> LabResult<bool>;

    /// Send one QMP `input-send-event` JSON command string to a running, owned VM.
    async fn send_qmp(&self, vm: &str, cmd: String) -> LabResult<()>;

    /// Non-blocking best-effort QMP release dispatched from synchronous `Drop` guards.
    fn spawn_best_effort_qmp(&self, vm: String, cmds: Vec<String>);
}

/// Production [`QmpInputSink`] backed by libvirt's `virDomainQemuMonitorCommand`.
pub(crate) struct LibvirtQmpSink {
    inner: Arc<Inner>,
}

impl LibvirtQmpSink {
    pub(crate) fn shared(inner: Arc<Inner>) -> Arc<dyn QmpInputSink> {
        Arc::new(Self { inner })
    }
}

#[async_trait]
impl QmpInputSink for LibvirtQmpSink {
    async fn verify_running_ours(&self, vm: &str) -> LabResult<()> {
        let inner = self.inner.clone();
        let name = vm.to_owned();
        tokio::task::spawn_blocking(move || {
            let conn = inner.conn()?;
            let _ = qmp_mouse::verify_running_ours_blocking(&inner, &conn, &name)?;
            Ok(())
        })
        .await
        .map_err(|e| join_err(&e))?
    }

    async fn verify_ours_and_active(&self, vm: &str) -> LabResult<bool> {
        let inner = self.inner.clone();
        let name = vm.to_owned();
        tokio::task::spawn_blocking(move || {
            let conn = inner.conn()?;
            let (dom, class, _) = lookup_for_with_facts(&inner, &conn, &name, Access::Destroy, 0)?;
            if class != DomainClass::Ours {
                return Err(LabError::forbidden(
                    format!(
                        "'{name}' wasn't created by this Testlab, so input can't be sent to it"
                    ),
                    None,
                ));
            }
            is_active(&dom, &name)
        })
        .await
        .map_err(|e| join_err(&e))?
    }

    async fn send_qmp(&self, vm: &str, cmd: String) -> LabResult<()> {
        let inner = self.inner.clone();
        let name = vm.to_owned();
        tokio::task::spawn_blocking(move || {
            let conn = inner.conn()?;
            qmp_mouse::send_qmp_cmd_blocking(&inner, &conn, &name, &cmd)
        })
        .await
        .map_err(|e| join_err(&e))?
    }

    fn spawn_best_effort_qmp(&self, vm: String, cmds: Vec<String>) {
        if cmds.is_empty() {
            return;
        }
        let inner = self.inner.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn_blocking(move || {
                let Ok(conn) = inner.conn() else {
                    return;
                };
                for cmd in cmds {
                    if let Err(err) = qmp_mouse::send_qmp_cmd_blocking(&inner, &conn, &vm, &cmd) {
                        tracing::debug!(
                            domain = %vm,
                            error = %err,
                            "best-effort RAII QMP input release skipped"
                        );
                        break;
                    }
                }
            });
        }
    }
}

#[derive(Default)]
struct VmHeldInput {
    keys: Vec<u32>,
    buttons: Vec<MouseButton>,
    watchdog: Option<tokio::task::JoinHandle<()>>,
}

impl VmHeldInput {
    fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    fn abort_watchdog(&mut self) {
        if let Some(handle) = self.watchdog.take() {
            handle.abort();
        }
    }
}

/// Per-VM tracker of currently held virtual keys, modifiers, and latching mouse buttons,
/// equipped with an idle-hold watchdog timer that automatically releases forgotten inputs.
pub struct InputTracker {
    vms: Mutex<HashMap<String, VmHeldInput>>,
    hold_timeout: Duration,
}

impl InputTracker {
    /// Create a new [`InputTracker`] using [`DEFAULT_HELD_INPUT_TIMEOUT`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_hold_timeout(DEFAULT_HELD_INPUT_TIMEOUT)
    }

    /// Create a new [`InputTracker`] with a custom safety auto-release `hold_timeout`.
    #[must_use]
    pub fn with_hold_timeout(hold_timeout: Duration) -> Self {
        Self {
            vms: Mutex::new(HashMap::new()),
            hold_timeout,
        }
    }

    /// Record keys as currently held down and arm/reset the per-VM safety release watchdog.
    pub(crate) fn record_keys_down(
        self: &Arc<Self>,
        vm: &str,
        keycodes: &[u32],
        sink: Option<Arc<dyn QmpInputSink>>,
    ) {
        if keycodes.is_empty() {
            return;
        }
        let mut map = self.vms.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = map.entry(vm.to_owned()).or_default();
        for &kc in keycodes {
            if !entry.keys.contains(&kc) {
                entry.keys.push(kc);
            }
        }
        self.arm_watchdog_locked(vm, entry, sink);
    }

    /// Remove released keys from the held set; disarms the watchdog when nothing remains held.
    pub fn record_keys_up(&self, vm: &str, keycodes: &[u32]) {
        if keycodes.is_empty() {
            return;
        }
        let mut map = self.vms.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = map.get_mut(vm) {
            entry.keys.retain(|k| !keycodes.contains(k));
            if entry.is_empty() {
                entry.abort_watchdog();
                map.remove(vm);
            }
        }
    }

    /// Record latching mouse button transitions (`Left`, `Middle`, `Right`) from a batch of
    /// [`MouseInputEvent`]s.
    pub(crate) fn record_mouse_events(
        self: &Arc<Self>,
        vm: &str,
        events: &[MouseInputEvent],
        sink: Option<Arc<dyn QmpInputSink>>,
    ) {
        let mut touched = false;
        let mut map = self.vms.lock().unwrap_or_else(PoisonError::into_inner);
        for ev in events {
            if let MouseInputEvent::Button { button, down } = *ev
                && qmp_mouse::is_latching_button(button)
            {
                touched = true;
                if down {
                    let entry = map.entry(vm.to_owned()).or_default();
                    if !entry.buttons.contains(&button) {
                        entry.buttons.push(button);
                    }
                } else if let Some(entry) = map.get_mut(vm) {
                    entry.buttons.retain(|b| *b != button);
                }
            }
        }
        if !touched {
            return;
        }
        if let Some(entry) = map.get_mut(vm) {
            if entry.is_empty() {
                entry.abort_watchdog();
                map.remove(vm);
            } else {
                self.arm_watchdog_locked(vm, entry, sink);
            }
        }
    }

    /// Drain all currently held keys and buttons for `vm` and cancel its safety watchdog.
    pub fn take_held(&self, vm: &str) -> (Vec<u32>, Vec<MouseButton>) {
        let mut map = self.vms.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(mut entry) = map.remove(vm) else {
            return (Vec::new(), Vec::new());
        };
        entry.abort_watchdog();
        (entry.keys, entry.buttons)
    }

    /// Snapshot currently held `(keys, buttons)` for `vm` (primarily for diagnostics and tests).
    pub fn snapshot_held(&self, vm: &str) -> (Vec<u32>, Vec<MouseButton>) {
        let map = self.vms.lock().unwrap_or_else(PoisonError::into_inner);
        map.get(vm).map_or_else(
            || (Vec::new(), Vec::new()),
            |e| (e.keys.clone(), e.buttons.clone()),
        )
    }

    /// Clear tracked held input state for `vm` without issuing QMP commands (used when a VM
    /// stops, hibernates, reboots, reverts, resizes, or is deleted).
    pub fn invalidate(&self, vm: &str) {
        let mut map = self.vms.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(mut entry) = map.remove(vm) {
            entry.abort_watchdog();
        }
    }

    fn arm_watchdog_locked(
        self: &Arc<Self>,
        vm: &str,
        entry: &mut VmHeldInput,
        sink: Option<Arc<dyn QmpInputSink>>,
    ) {
        entry.abort_watchdog();
        if entry.is_empty() || self.hold_timeout.is_zero() {
            return;
        }
        let Some(sink) = sink else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let tracker = Arc::clone(self);
        let vm_owned = vm.to_owned();
        let timeout = self.hold_timeout;
        entry.watchdog = Some(handle.spawn(async move {
            tokio::time::sleep(timeout).await;
            let (keys, buttons) = tracker.take_held(&vm_owned);
            let cmds = build_release_commands(&keys, &buttons);
            if !cmds.is_empty() {
                tracing::warn!(
                    domain = %vm_owned,
                    held_keys = keys.len(),
                    held_buttons = buttons.len(),
                    timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                    "auto-releasing held virtual inputs after safety hold timeout"
                );
                for cmd in cmds {
                    let _ = sink.send_qmp(&vm_owned, cmd).await;
                }
            }
        }));
    }
}

impl Default for InputTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for InputTracker {
    fn drop(&mut self) {
        let mut map = self.vms.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, mut entry) in map.drain() {
            entry.abort_watchdog();
        }
    }
}

/// Shared per-provider input tracking + display geometry cache stored inside [`Inner`].
pub(crate) struct InputState {
    pub(crate) tracker: Arc<InputTracker>,
    pub(crate) geometry: DisplayGeometryCache,
}

impl InputState {
    pub(crate) fn new() -> Self {
        Self {
            tracker: Arc::new(InputTracker::new()),
            geometry: DisplayGeometryCache::new(),
        }
    }

    /// Invalidate both held-input tracking and cached display geometry for `vm`.
    pub(crate) fn invalidate_vm(&self, vm: &str) {
        self.tracker.invalidate(vm);
        self.geometry.invalidate(vm);
    }
}

/// Build QMP `input-send-event` release commands (in reverse LIFO order) for held keys and
/// latching mouse buttons.
pub fn build_release_commands(keys: &[u32], buttons: &[MouseButton]) -> Vec<String> {
    let mut cmds = Vec::new();
    if !keys.is_empty()
        && let Ok(cmd) = qmp_key::qmp_key_chord_event(keys, false)
    {
        cmds.push(cmd);
    }
    if let Some(cmd) = qmp_mouse::qmp_release_buttons(buttons) {
        cmds.push(cmd);
    }
    cmds
}

/// RAII guard that automatically releases all currently held keys and mouse buttons on `vm` if
/// an async input sequence is cancelled (dropped mid-flight) or unwinds before calling
/// [`Self::disarm`].
struct SequenceCancelGuard {
    vm: String,
    tracker: Arc<InputTracker>,
    sink: Arc<dyn QmpInputSink>,
    armed: bool,
}

impl SequenceCancelGuard {
    fn new(vm: &str, tracker: Arc<InputTracker>, sink: Arc<dyn QmpInputSink>) -> Self {
        Self {
            vm: vm.to_owned(),
            tracker,
            sink,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SequenceCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (keys, buttons) = self.tracker.take_held(&self.vm);
        let cmds = build_release_commands(&keys, &buttons);
        if !cmds.is_empty() {
            self.sink.spawn_best_effort_qmp(self.vm.clone(), cmds);
        }
    }
}

/// Execute a batched sequence of [`KeyChordStep`]s (`Press`, `Down`, `Up`, `Hold { hold_ms }`)
/// via QMP `input-send-event` with RAII cancellation/error release and per-VM held-input tracking.
pub(crate) async fn execute_key_sequence(
    tracker: &Arc<InputTracker>,
    sink: &Arc<dyn QmpInputSink>,
    vm: &str,
    steps: &[KeyChordStep],
    default_hold: Duration,
    default_delay: Duration,
) -> LabResult<()> {
    // Validate every keycode upfront before touching the guest.
    qmp_key::validate_key_steps(steps)?;
    if steps.is_empty() {
        return sink.verify_running_ours(vm).await;
    }

    let mut guard = SequenceCancelGuard::new(vm, Arc::clone(tracker), Arc::clone(sink));

    for (idx, step) in steps.iter().enumerate() {
        if !step.keycodes.is_empty() {
            let res = match step.action {
                KeyAction::Press => {
                    execute_press_or_hold(tracker, sink, vm, &step.keycodes, default_hold).await
                }
                KeyAction::Hold { hold_ms } => {
                    execute_press_or_hold(
                        tracker,
                        sink,
                        vm,
                        &step.keycodes,
                        Duration::from_millis(u64::from(hold_ms)),
                    )
                    .await
                }
                KeyAction::Down => {
                    let cmd = qmp_key::qmp_key_chord_event(&step.keycodes, true)?;
                    let r = sink.send_qmp(vm, cmd).await;
                    if r.is_ok() {
                        tracker.record_keys_down(vm, &step.keycodes, Some(Arc::clone(sink)));
                    }
                    r
                }
                KeyAction::Up => {
                    let cmd = qmp_key::qmp_key_chord_event(&step.keycodes, false)?;
                    let r = sink.send_qmp(vm, cmd).await;
                    if r.is_ok() {
                        tracker.record_keys_up(vm, &step.keycodes);
                    }
                    r
                }
            };
            if let Err(err) = res {
                let _ = release_tracked_inputs_now(tracker, sink, vm).await;
                guard.disarm();
                return Err(err);
            }
        }

        if idx + 1 < steps.len() {
            let pause = step
                .delay_ms
                .map_or(default_delay, |ms| Duration::from_millis(u64::from(ms)));
            if !pause.is_zero() {
                tokio::time::sleep(pause).await;
            }
        }
    }

    guard.disarm();
    Ok(())
}

async fn execute_press_or_hold(
    tracker: &Arc<InputTracker>,
    sink: &Arc<dyn QmpInputSink>,
    vm: &str,
    keycodes: &[u32],
    hold: Duration,
) -> LabResult<()> {
    let down_cmd = qmp_key::qmp_key_chord_event(keycodes, true)?;
    sink.send_qmp(vm, down_cmd).await?;
    tracker.record_keys_down(vm, keycodes, Some(Arc::clone(sink)));

    if !hold.is_zero() {
        tokio::time::sleep(hold).await;
    }

    let up_cmd = qmp_key::qmp_key_chord_event(keycodes, false)?;
    let up_res = sink.send_qmp(vm, up_cmd).await;
    if up_res.is_ok() {
        tracker.record_keys_up(vm, keycodes);
    }
    up_res
}

/// Execute a batched sequence of [`MouseStep`]s via QMP `input-send-event`, honoring each step's
/// `dwell_ms` with RAII cancellation/error release and per-VM latching button tracking.
pub(crate) async fn execute_mouse_sequence(
    tracker: &Arc<InputTracker>,
    sink: &Arc<dyn QmpInputSink>,
    vm: &str,
    steps: &[MouseStep],
) -> LabResult<()> {
    if steps.is_empty() {
        return sink.verify_running_ours(vm).await;
    }

    let mut guard = SequenceCancelGuard::new(vm, Arc::clone(tracker), Arc::clone(sink));

    for step in steps {
        if !step.events.is_empty() {
            let cmd = qmp_mouse::qmp_input_send_event(&step.events);
            if let Err(err) = sink.send_qmp(vm, cmd).await {
                let _ = release_tracked_inputs_now(tracker, sink, vm).await;
                guard.disarm();
                return Err(err);
            }
            tracker.record_mouse_events(vm, &step.events, Some(Arc::clone(sink)));
        }
        if let Some(dwell_ms) = step.dwell_ms
            && dwell_ms > 0
        {
            tokio::time::sleep(Duration::from_millis(u64::from(dwell_ms))).await;
        }
    }

    guard.disarm();
    Ok(())
}

/// Release all currently tracked held keys and mouse buttons on `vm` immediately via QMP.
async fn release_tracked_inputs_now(
    tracker: &Arc<InputTracker>,
    sink: &Arc<dyn QmpInputSink>,
    vm: &str,
) -> LabResult<()> {
    let (keys, buttons) = tracker.take_held(vm);
    let cmds = build_release_commands(&keys, &buttons);
    let mut first_err: Option<LabError> = None;
    for cmd in cmds {
        if let Err(err) = sink.send_qmp(vm, cmd).await
            && first_err.is_none()
        {
            first_err = Some(err);
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Verify ownership (`DomainClass::Ours`), clear any tracked held inputs, and emit QMP release
/// events when the VM is currently running.
pub(crate) async fn release_all_inputs(
    tracker: &Arc<InputTracker>,
    sink: &Arc<dyn QmpInputSink>,
    vm: &str,
) -> LabResult<()> {
    let active = sink.verify_ours_and_active(vm).await?;
    if !active {
        tracker.invalidate(vm);
        return Ok(());
    }
    release_tracked_inputs_now(tracker, sink, vm).await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use lab_core::keymap::code;
    use serde_json::Value;

    use super::*;

    struct MockQmpSink {
        sent: Mutex<Vec<(String, String)>>,
        fail_on_call: Option<usize>,
        calls: AtomicUsize,
        active: bool,
    }

    impl MockQmpSink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                sent: Mutex::new(Vec::new()),
                fail_on_call: None,
                calls: AtomicUsize::new(0),
                active: true,
            })
        }

        fn failing_at(call_index: usize) -> Arc<Self> {
            Arc::new(Self {
                sent: Mutex::new(Vec::new()),
                fail_on_call: Some(call_index),
                calls: AtomicUsize::new(0),
                active: true,
            })
        }

        fn commands(&self) -> Vec<Value> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .map(|(_, c)| serde_json::from_str(c).unwrap())
                .collect()
        }
    }

    #[async_trait]
    impl QmpInputSink for MockQmpSink {
        async fn verify_running_ours(&self, _vm: &str) -> LabResult<()> {
            if self.active {
                Ok(())
            } else {
                Err(LabError::invalid("not running", None))
            }
        }

        async fn verify_ours_and_active(&self, _vm: &str) -> LabResult<bool> {
            Ok(self.active)
        }

        async fn send_qmp(&self, vm: &str, cmd: String) -> LabResult<()> {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_on_call == Some(idx) {
                return Err(LabError::backend("injected QMP failure", None));
            }
            self.sent.lock().unwrap().push((vm.to_owned(), cmd));
            Ok(())
        }

        fn spawn_best_effort_qmp(&self, vm: String, cmds: Vec<String>) {
            let mut guard = self.sent.lock().unwrap();
            for cmd in cmds {
                guard.push((vm.clone(), cmd));
            }
        }
    }

    #[tokio::test]
    async fn key_sequence_handles_press_down_up_hold_and_release_all() {
        let tracker = Arc::new(InputTracker::with_hold_timeout(Duration::from_secs(30)));
        let mock = MockQmpSink::new();
        let sink: Arc<dyn QmpInputSink> = mock.clone();

        // Press 'a', Hold 'Shift+b' 10ms, then keep 'Ctrl' Down.
        let steps = vec![
            KeyChordStep::press(vec![code::A]),
            KeyChordStep {
                keycodes: vec![code::LEFTSHIFT, code::B],
                action: KeyAction::Hold { hold_ms: 10 },
                delay_ms: Some(5),
            },
            KeyChordStep {
                keycodes: vec![code::LEFTCTRL],
                action: KeyAction::Down,
                delay_ms: None,
            },
        ];
        execute_key_sequence(
            &tracker,
            &sink,
            "tl-vm1",
            &steps,
            Duration::ZERO,
            Duration::ZERO,
        )
        .await
        .unwrap();

        // Only LEFTCTRL remains held.
        assert_eq!(
            tracker.snapshot_held("tl-vm1"),
            (vec![code::LEFTCTRL], vec![])
        );

        // Explicit MouseDown latches Left button too.
        execute_mouse_sequence(
            &tracker,
            &sink,
            "tl-vm1",
            &[MouseStep::new(
                vec![MouseInputEvent::Button {
                    button: MouseButton::Left,
                    down: true,
                }],
                None,
            )],
        )
        .await
        .unwrap();
        assert_eq!(
            tracker.snapshot_held("tl-vm1"),
            (vec![code::LEFTCTRL], vec![MouseButton::Left])
        );

        // release_all_inputs releases both LEFTCTRL and Left button and clears state.
        release_all_inputs(&tracker, &sink, "tl-vm1").await.unwrap();
        assert_eq!(tracker.snapshot_held("tl-vm1"), (vec![], vec![]));

        let cmds = mock.commands();
        // Press(down+up) + Hold(down+up) + Down + MouseDown + release(key up) + release(btn up) = 8
        assert_eq!(cmds.len(), 8);
        assert_eq!(cmds[6]["arguments"]["events"][0]["data"]["down"], false);
        assert_eq!(
            cmds[6]["arguments"]["events"][0]["data"]["key"]["data"],
            "ctrl"
        );
        assert_eq!(cmds[7]["arguments"]["events"][0]["data"]["down"], false);
        assert_eq!(cmds[7]["arguments"]["events"][0]["data"]["button"], "left");
    }

    #[tokio::test]
    async fn mid_sequence_error_auto_releases_held_modifiers() {
        let tracker = Arc::new(InputTracker::with_hold_timeout(Duration::from_secs(30)));
        // Call 0 = Ctrl down succeeds, Call 1 = 'c' down fails, Call 2 = auto-release Ctrl up succeeds!
        let mock = MockQmpSink::failing_at(1);
        let sink: Arc<dyn QmpInputSink> = mock.clone();

        let steps = vec![
            KeyChordStep {
                keycodes: vec![code::LEFTCTRL],
                action: KeyAction::Down,
                delay_ms: None,
            },
            KeyChordStep::press(vec![code::C]),
        ];
        let err = execute_key_sequence(
            &tracker,
            &sink,
            "tl-vm1",
            &steps,
            Duration::ZERO,
            Duration::ZERO,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "backend");

        // Tracker is completely clean and Ctrl-up was emitted!
        assert_eq!(tracker.snapshot_held("tl-vm1"), (vec![], vec![]));
        let cmds = mock.commands();
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0]["arguments"]["events"][0]["data"]["down"], true);
        assert_eq!(cmds[1]["arguments"]["events"][0]["data"]["down"], false);
        assert_eq!(
            cmds[1]["arguments"]["events"][0]["data"]["key"]["data"],
            "ctrl"
        );
    }

    #[tokio::test]
    async fn dropping_future_mid_hold_triggers_raii_auto_release() {
        let tracker = Arc::new(InputTracker::with_hold_timeout(Duration::from_secs(30)));
        let mock = MockQmpSink::new();
        let sink: Arc<dyn QmpInputSink> = mock.clone();

        let steps = vec![KeyChordStep {
            keycodes: vec![code::LEFTALT, code::TAB],
            action: KeyAction::Hold { hold_ms: 5_000 },
            delay_ms: None,
        }];

        // Cancel the future after 20ms while it is sleeping inside the 5s hold.
        let timed = tokio::time::timeout(
            Duration::from_millis(20),
            execute_key_sequence(
                &tracker,
                &sink,
                "tl-vm1",
                &steps,
                Duration::ZERO,
                Duration::ZERO,
            ),
        )
        .await;
        assert!(timed.is_err(), "expected hold future to time out and drop");

        // RAII Drop guard immediately released Tab + LeftAlt in reverse LIFO order!
        assert_eq!(tracker.snapshot_held("tl-vm1"), (vec![], vec![]));
        let cmds = mock.commands();
        assert_eq!(cmds.len(), 2);
        let release_events = cmds[1]["arguments"]["events"].as_array().unwrap();
        assert_eq!(release_events.len(), 2);
        assert_eq!(release_events[0]["data"]["down"], false);
        assert_eq!(release_events[0]["data"]["key"]["data"], "tab");
        assert_eq!(release_events[1]["data"]["down"], false);
        assert_eq!(release_events[1]["data"]["key"]["data"], "alt");
    }

    #[tokio::test]
    async fn safety_hold_timeout_auto_releases_forgotten_modifiers() {
        let tracker = Arc::new(InputTracker::with_hold_timeout(Duration::from_millis(35)));
        let mock = MockQmpSink::new();
        let sink: Arc<dyn QmpInputSink> = mock.clone();

        execute_key_sequence(
            &tracker,
            &sink,
            "tl-vm1",
            &[KeyChordStep {
                keycodes: vec![code::LEFTSHIFT],
                action: KeyAction::Down,
                delay_ms: None,
            }],
            Duration::ZERO,
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert_eq!(
            tracker.snapshot_held("tl-vm1"),
            (vec![code::LEFTSHIFT], vec![])
        );

        // Wait past the 35ms watchdog timeout.
        tokio::time::sleep(Duration::from_millis(80)).await;

        assert_eq!(tracker.snapshot_held("tl-vm1"), (vec![], vec![]));
        let cmds = mock.commands();
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[1]["arguments"]["events"][0]["data"]["down"], false);
        assert_eq!(
            cmds[1]["arguments"]["events"][0]["data"]["key"]["data"],
            "shift"
        );
    }

    #[test]
    fn display_geometry_cache_inserts_updates_and_invalidates() {
        let cache = DisplayGeometryCache::new();
        assert_eq!(cache.get("tl-vm1"), None);

        // Zero dimensions are ignored.
        cache.insert_physical("tl-vm1", 0, 800);
        assert_eq!(cache.get("tl-vm1"), None);

        cache.insert_physical("tl-vm1", 1280, 800);
        assert_eq!(
            cache.get("tl-vm1"),
            Some(DisplayGeometry::from_physical(1280, 800))
        );

        cache.insert_physical("tl-vm1", 1920, 1080);
        assert_eq!(
            cache.get("tl-vm1"),
            Some(DisplayGeometry::from_physical(1920, 1080))
        );

        cache.invalidate("tl-vm1");
        assert_eq!(cache.get("tl-vm1"), None);
    }
}
