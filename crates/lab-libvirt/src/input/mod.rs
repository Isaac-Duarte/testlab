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
///
/// Kept lean (12 ms, matching QEMU's native `sendkey` default) and further tightened when callers
/// pass a smaller per-step `delay_ms` so 150+ char typing batches stay fast without dropping keys.
pub const DEFAULT_KEY_HOLD: Duration = Duration::from_millis(12);

/// Minimum key hold dwell when a caller requests fast typing (`delay_ms < DEFAULT_KEY_HOLD`)
/// while `default_hold` is non-zero.
const MIN_FAST_KEY_HOLD: Duration = Duration::from_millis(4);

/// Lead/trail settle delay between pressing/releasing modifiers and primary keys in a chord.
///
/// Prevents guest OSes (notably Windows 11 PS/2 `i8042` + `WinUI` 3) from dropping `Shift` when
/// modifier and base key arrive in the same millisecond burst.
const MODIFIER_SETTLE_DELAY: Duration = Duration::from_millis(8);

const fn is_modifier_evdev(keycode: u32) -> bool {
    use lab_core::keymap::code;
    matches!(
        keycode,
        code::LEFTCTRL
            | code::RIGHTCTRL
            | code::LEFTSHIFT
            | code::RIGHTSHIFT
            | code::LEFTALT
            | code::RIGHTALT
            | code::LEFTMETA
            | code::RIGHTMETA
    )
}

fn split_chord_modifiers(keycodes: &[u32]) -> (Vec<u32>, Vec<u32>) {
    let mut mods = Vec::new();
    let mut keys = Vec::new();
    for &kc in keycodes {
        if is_modifier_evdev(kc) {
            mods.push(kc);
        } else {
            keys.push(kc);
        }
    }
    (mods, keys)
}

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
    /// Verify `vm` is owned by this instance (`DomainClass::Ours`) and currently running,
    /// returning an opaque domain token (UUID on libvirt) for zero-XML-dump batch QMP sends.
    async fn verify_running_ours_token(&self, vm: &str) -> LabResult<String>;

    /// Verify `vm` is owned by this instance (`DomainClass::Ours`) and return whether it is
    /// currently running (`Ok(false)` when stopped/hibernated).
    async fn verify_ours_and_active(&self, vm: &str) -> LabResult<bool>;

    /// Send one QMP `input-send-event` JSON command string to an already-verified domain token.
    async fn send_qmp_verified(&self, vm: &str, token: &str, cmd: String) -> LabResult<()>;

    /// Send one QMP `input-send-event` JSON command string to a running, owned VM (re-verifying
    /// ownership on standalone calls such as watchdog auto-release).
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
    async fn verify_running_ours_token(&self, vm: &str) -> LabResult<String> {
        let inner = self.inner.clone();
        let name = vm.to_owned();
        tokio::task::spawn_blocking(move || {
            let conn = inner.conn()?;
            qmp_mouse::verify_running_ours_uuid_blocking(&inner, &conn, &name)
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

    async fn send_qmp_verified(&self, vm: &str, token: &str, cmd: String) -> LabResult<()> {
        let inner = self.inner.clone();
        let name = vm.to_owned();
        let uuid = token.to_owned();
        tokio::task::spawn_blocking(move || {
            let conn = inner.conn()?;
            qmp_mouse::send_qmp_cmd_by_uuid_blocking(&conn, &name, &uuid, &cmd)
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
    generation: u64,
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
        entry.generation = entry.generation.wrapping_add(1);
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
            entry.generation = entry.generation.wrapping_add(1);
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
            entry.generation = entry.generation.wrapping_add(1);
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

    /// Drain held keys and buttons ONLY if `vm`'s mutation generation still equals `expected_gen`.
    ///
    /// Prevents a stale watchdog timer that already finished sleeping from releasing inputs that
    /// were pressed after the watchdog was superseded.
    pub fn take_held_if_generation(
        &self,
        vm: &str,
        expected_gen: u64,
    ) -> (Vec<u32>, Vec<MouseButton>) {
        let mut map = self.vms.lock().unwrap_or_else(PoisonError::into_inner);
        let matches_gen = map.get(vm).is_some_and(|e| e.generation == expected_gen);
        if !matches_gen {
            return (Vec::new(), Vec::new());
        }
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
        let expected_gen = entry.generation;
        entry.watchdog = Some(handle.spawn(async move {
            tokio::time::sleep(timeout).await;
            let (keys, buttons) = tracker.take_held_if_generation(&vm_owned, expected_gen);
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

/// Compute the effective key hold dwell for a [`KeyAction::Press`] step so fast typing batches
/// (`delay_ms < DEFAULT_KEY_HOLD`) are not artificially throttled by a 25ms per-character floor.
pub(crate) fn effective_press_hold(default_hold: Duration, step_delay: Duration) -> Duration {
    if default_hold.is_zero() {
        return Duration::ZERO;
    }
    if step_delay.is_zero() {
        default_hold.min(MIN_FAST_KEY_HOLD)
    } else {
        default_hold.min(step_delay.max(MIN_FAST_KEY_HOLD))
    }
}

/// Execute a batched sequence of [`KeyChordStep`]s (`Press`, `Down`, `Up`, `Hold { hold_ms }`)
/// via QMP `input-send-event` with once-per-batch ownership verification, RAII cancellation/error
/// release, and per-VM held-input tracking.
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
    // Verify ADR-0003 ownership & running state ONCE for the entire batch (avoiding 2x XML dumps
    // per keystroke on 150+ char typing sequences).
    let token = sink.verify_running_ours_token(vm).await?;
    if steps.is_empty() {
        return Ok(());
    }

    let mut guard = SequenceCancelGuard::new(vm, Arc::clone(tracker), Arc::clone(sink));

    for (idx, step) in steps.iter().enumerate() {
        let step_delay = step
            .delay_ms
            .map_or(default_delay, |ms| Duration::from_millis(u64::from(ms)));
        if !step.keycodes.is_empty() {
            let res = match step.action {
                KeyAction::Press => {
                    let hold = effective_press_hold(default_hold, step_delay);
                    execute_press_or_hold(tracker, sink, vm, &token, &step.keycodes, hold).await
                }
                KeyAction::Hold { hold_ms } => {
                    execute_press_or_hold(
                        tracker,
                        sink,
                        vm,
                        &token,
                        &step.keycodes,
                        Duration::from_millis(u64::from(hold_ms)),
                    )
                    .await
                }
                KeyAction::Down => {
                    let cmd = qmp_key::qmp_key_chord_event(&step.keycodes, true)?;
                    let r = sink.send_qmp_verified(vm, &token, cmd).await;
                    if r.is_ok() {
                        tracker.record_keys_down(vm, &step.keycodes, Some(Arc::clone(sink)));
                    }
                    r
                }
                KeyAction::Up => {
                    let cmd = qmp_key::qmp_key_chord_event(&step.keycodes, false)?;
                    let r = sink.send_qmp_verified(vm, &token, cmd).await;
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

        if idx + 1 < steps.len() && !step_delay.is_zero() {
            tokio::time::sleep(step_delay).await;
        }
    }

    guard.disarm();
    Ok(())
}

async fn execute_press_or_hold(
    tracker: &Arc<InputTracker>,
    sink: &Arc<dyn QmpInputSink>,
    vm: &str,
    token: &str,
    keycodes: &[u32],
    hold: Duration,
) -> LabResult<()> {
    if !hold.is_zero() {
        let (mods, keys) = split_chord_modifiers(keycodes);
        if !mods.is_empty() && !keys.is_empty() {
            let mod_settle = MODIFIER_SETTLE_DELAY.min(hold);

            let mods_down = qmp_key::qmp_key_chord_event(&mods, true)?;
            sink.send_qmp_verified(vm, token, mods_down).await?;
            tracker.record_keys_down(vm, &mods, Some(Arc::clone(sink)));

            tokio::time::sleep(mod_settle).await;

            let keys_down = qmp_key::qmp_key_chord_event(&keys, true)?;
            sink.send_qmp_verified(vm, token, keys_down).await?;
            tracker.record_keys_down(vm, &keys, Some(Arc::clone(sink)));

            tokio::time::sleep(hold).await;

            let keys_up = qmp_key::qmp_key_chord_event(&keys, false)?;
            sink.send_qmp_verified(vm, token, keys_up).await?;
            tracker.record_keys_up(vm, &keys);

            tokio::time::sleep(mod_settle).await;

            let mods_up = qmp_key::qmp_key_chord_event(&mods, false)?;
            let mods_up_res = sink.send_qmp_verified(vm, token, mods_up).await;
            if mods_up_res.is_ok() {
                tracker.record_keys_up(vm, &mods);
            }
            return mods_up_res;
        }
    }

    let down_cmd = qmp_key::qmp_key_chord_event(keycodes, true)?;
    sink.send_qmp_verified(vm, token, down_cmd).await?;
    tracker.record_keys_down(vm, keycodes, Some(Arc::clone(sink)));

    if !hold.is_zero() {
        tokio::time::sleep(hold).await;
    }

    let up_cmd = qmp_key::qmp_key_chord_event(keycodes, false)?;
    let up_res = sink.send_qmp_verified(vm, token, up_cmd).await;
    if up_res.is_ok() {
        tracker.record_keys_up(vm, keycodes);
    }
    up_res
}

/// Execute a batched sequence of [`MouseStep`]s via QMP `input-send-event`, honoring each step's
/// `dwell_ms` with once-per-batch ownership verification, RAII cancellation/error release, and
/// per-VM latching button tracking.
pub(crate) async fn execute_mouse_sequence(
    tracker: &Arc<InputTracker>,
    sink: &Arc<dyn QmpInputSink>,
    vm: &str,
    steps: &[MouseStep],
) -> LabResult<()> {
    let token = sink.verify_running_ours_token(vm).await?;
    if steps.is_empty() {
        return Ok(());
    }

    let mut guard = SequenceCancelGuard::new(vm, Arc::clone(tracker), Arc::clone(sink));

    for step in steps {
        if !step.events.is_empty() {
            let cmd = qmp_mouse::qmp_input_send_event(&step.events);
            if let Err(err) = sink.send_qmp_verified(vm, &token, cmd).await {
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
        verify_calls: AtomicUsize,
        unverified_qmp_calls: AtomicUsize,
        active: bool,
    }

    impl MockQmpSink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                sent: Mutex::new(Vec::new()),
                fail_on_call: None,
                calls: AtomicUsize::new(0),
                verify_calls: AtomicUsize::new(0),
                unverified_qmp_calls: AtomicUsize::new(0),
                active: true,
            })
        }

        fn failing_at(call_index: usize) -> Arc<Self> {
            Arc::new(Self {
                sent: Mutex::new(Vec::new()),
                fail_on_call: Some(call_index),
                calls: AtomicUsize::new(0),
                verify_calls: AtomicUsize::new(0),
                unverified_qmp_calls: AtomicUsize::new(0),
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
        async fn verify_running_ours_token(&self, _vm: &str) -> LabResult<String> {
            self.verify_calls.fetch_add(1, Ordering::SeqCst);
            if self.active {
                Ok("mock-uuid-1".into())
            } else {
                Err(LabError::invalid("not running", None))
            }
        }

        async fn verify_ours_and_active(&self, _vm: &str) -> LabResult<bool> {
            Ok(self.active)
        }

        async fn send_qmp_verified(&self, vm: &str, token: &str, cmd: String) -> LabResult<()> {
            assert_eq!(token, "mock-uuid-1");
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_on_call == Some(idx) {
                return Err(LabError::backend("injected QMP failure", None));
            }
            self.sent.lock().unwrap().push((vm.to_owned(), cmd));
            Ok(())
        }

        async fn send_qmp(&self, vm: &str, cmd: String) -> LabResult<()> {
            self.unverified_qmp_calls.fetch_add(1, Ordering::SeqCst);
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
        // Press(down+up=2) + staged Hold(shift down, b down, b up, shift up=4) + Down(1) + MouseDown(1) + release(key up=1, btn up=1) = 10
        assert_eq!(cmds.len(), 10);
        assert_eq!(
            cmds[2]["arguments"]["events"][0]["data"]["key"]["data"],
            "shift"
        );
        assert_eq!(cmds[2]["arguments"]["events"][0]["data"]["down"], true);
        assert_eq!(
            cmds[3]["arguments"]["events"][0]["data"]["key"]["data"],
            "b"
        );
        assert_eq!(cmds[3]["arguments"]["events"][0]["data"]["down"], true);
        assert_eq!(
            cmds[4]["arguments"]["events"][0]["data"]["key"]["data"],
            "b"
        );
        assert_eq!(cmds[4]["arguments"]["events"][0]["data"]["down"], false);
        assert_eq!(
            cmds[5]["arguments"]["events"][0]["data"]["key"]["data"],
            "shift"
        );
        assert_eq!(cmds[5]["arguments"]["events"][0]["data"]["down"], false);
        assert_eq!(cmds[8]["arguments"]["events"][0]["data"]["down"], false);
        assert_eq!(
            cmds[8]["arguments"]["events"][0]["data"]["key"]["data"],
            "ctrl"
        );
        assert_eq!(cmds[9]["arguments"]["events"][0]["data"]["down"], false);
        assert_eq!(cmds[9]["arguments"]["events"][0]["data"]["button"], "left");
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

        // Cancel the future after 40ms (past the 8ms modifier lead) while sleeping inside the 5s hold.
        let timed = tokio::time::timeout(
            Duration::from_millis(40),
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

        // Staged press emitted alt-down then tab-down; RAII Drop guard immediately released
        // Tab + LeftAlt in reverse LIFO order!
        assert_eq!(tracker.snapshot_held("tl-vm1"), (vec![], vec![]));
        let cmds = mock.commands();
        assert_eq!(cmds.len(), 3);
        assert_eq!(
            cmds[0]["arguments"]["events"][0]["data"]["key"]["data"],
            "alt"
        );
        assert_eq!(cmds[0]["arguments"]["events"][0]["data"]["down"], true);
        assert_eq!(
            cmds[1]["arguments"]["events"][0]["data"]["key"]["data"],
            "tab"
        );
        assert_eq!(cmds[1]["arguments"]["events"][0]["data"]["down"], true);
        let release_events = cmds[2]["arguments"]["events"].as_array().unwrap();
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

    #[tokio::test]
    async fn batch_typing_150_chars_verifies_ownership_once_and_runs_fast() {
        let tracker = Arc::new(InputTracker::with_hold_timeout(Duration::from_secs(30)));
        let mock = MockQmpSink::new();
        let sink: Arc<dyn QmpInputSink> = mock.clone();

        let steps: Vec<KeyChordStep> = (0..150)
            .map(|_| KeyChordStep::press(vec![code::A]))
            .collect();
        let started = std::time::Instant::now();
        execute_key_sequence(
            &tracker,
            &sink,
            "tl-vm1",
            &steps,
            DEFAULT_KEY_HOLD,
            Duration::ZERO,
        )
        .await
        .unwrap();
        let elapsed = started.elapsed();

        // Ownership / XML dump must happen ONCE for the whole 150-char batch, not 300x!
        assert_eq!(mock.verify_calls.load(Ordering::SeqCst), 1);
        assert_eq!(mock.unverified_qmp_calls.load(Ordering::SeqCst), 0);
        assert_eq!(mock.commands().len(), 300);
        // With tightened 4ms fast hold (vs old 25ms * 150 = 3.75s), 150 chars finishes well under 2s.
        assert!(
            elapsed < Duration::from_secs(2),
            "150-char fast batch typing took too long: {elapsed:?}"
        );
        assert_eq!(
            effective_press_hold(DEFAULT_KEY_HOLD, Duration::from_millis(0)),
            Duration::from_millis(4)
        );
        assert_eq!(
            effective_press_hold(DEFAULT_KEY_HOLD, Duration::from_millis(5)),
            Duration::from_millis(5)
        );
        assert_eq!(
            effective_press_hold(DEFAULT_KEY_HOLD, Duration::from_millis(25)),
            DEFAULT_KEY_HOLD
        );
    }

    #[test]
    fn input_tracker_stale_watchdog_generation_never_releases_newly_pressed_keys() {
        let tracker = Arc::new(InputTracker::with_hold_timeout(Duration::from_secs(30)));
        tracker.record_keys_down("tl-vm1", &[code::LEFTCTRL], None);
        let gen1 = tracker
            .vms
            .lock()
            .unwrap()
            .get("tl-vm1")
            .unwrap()
            .generation;

        // A second key press advances generation, superseding the prior watchdog.
        tracker.record_keys_down("tl-vm1", &[code::LEFTSHIFT], None);
        let gen2 = tracker
            .vms
            .lock()
            .unwrap()
            .get("tl-vm1")
            .unwrap()
            .generation;
        assert_ne!(gen1, gen2);

        // Stale watchdog firing with `gen1` MUST be a no-op.
        assert_eq!(
            tracker.take_held_if_generation("tl-vm1", gen1),
            (vec![], vec![])
        );
        assert_eq!(
            tracker.snapshot_held("tl-vm1"),
            (vec![code::LEFTCTRL, code::LEFTSHIFT], vec![])
        );

        // Matching generation `gen2` drains cleanly.
        assert_eq!(
            tracker.take_held_if_generation("tl-vm1", gen2),
            (vec![code::LEFTCTRL, code::LEFTSHIFT], vec![])
        );
        assert_eq!(tracker.snapshot_held("tl-vm1"), (vec![], vec![]));
    }

    #[tokio::test]
    async fn shifted_press_stages_modifier_lead_and_trail_and_releases_on_mid_chord_error() {
        let tracker = Arc::new(InputTracker::with_hold_timeout(Duration::from_secs(30)));
        let mock = MockQmpSink::new();
        let sink: Arc<dyn QmpInputSink> = mock.clone();

        // Typing 'L' with DEFAULT_KEY_HOLD stages Shift down -> 8ms -> L down -> 12ms -> L up -> 8ms -> Shift up.
        let start = tokio::time::Instant::now();
        execute_key_sequence(
            &tracker,
            &sink,
            "tl-vm1",
            &[KeyChordStep::press(vec![code::LEFTSHIFT, code::L])],
            DEFAULT_KEY_HOLD,
            Duration::from_millis(40),
        )
        .await
        .unwrap();
        let min_elapsed = MODIFIER_SETTLE_DELAY + DEFAULT_KEY_HOLD + MODIFIER_SETTLE_DELAY;
        assert!(
            start.elapsed() >= min_elapsed,
            "expected staged chord >= {min_elapsed:?}, got {:?}",
            start.elapsed()
        );
        let cmds = mock.commands();
        assert_eq!(cmds.len(), 4);
        let seq: Vec<(&str, bool)> = cmds
            .iter()
            .map(|c| {
                let ev = &c["arguments"]["events"][0]["data"];
                (
                    ev["key"]["data"].as_str().unwrap(),
                    ev["down"].as_bool().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            seq,
            vec![("shift", true), ("l", true), ("l", false), ("shift", false),]
        );
        assert_eq!(tracker.snapshot_held("tl-vm1"), (vec![], vec![]));

        // If pressing 'L' fails after Shift went down (call index 1), Shift is auto-released.
        let fail_mock = MockQmpSink::failing_at(1);
        let fail_sink: Arc<dyn QmpInputSink> = fail_mock.clone();
        let err = execute_key_sequence(
            &tracker,
            &fail_sink,
            "tl-vm1",
            &[KeyChordStep::press(vec![code::LEFTSHIFT, code::L])],
            DEFAULT_KEY_HOLD,
            Duration::from_millis(40),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code(), "backend");
        assert_eq!(tracker.snapshot_held("tl-vm1"), (vec![], vec![]));
        let fail_cmds = fail_mock.commands();
        assert_eq!(fail_cmds.len(), 2);
        assert_eq!(
            fail_cmds[0]["arguments"]["events"][0]["data"]["key"]["data"],
            "shift"
        );
        assert_eq!(fail_cmds[0]["arguments"]["events"][0]["data"]["down"], true);
        assert_eq!(
            fail_cmds[1]["arguments"]["events"][0]["data"]["key"]["data"],
            "shift"
        );
        assert_eq!(
            fail_cmds[1]["arguments"]["events"][0]["data"]["down"],
            false
        );
    }
}
