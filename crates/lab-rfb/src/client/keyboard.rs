//! RFB keyboard input injection, key-event encoding, and RAII held-input cleanup.

use std::time::Duration;

use lab_core::{KeyAction, KeyChordStep};

use super::pointer::encode_pointer_event;
use super::{MSG_KEY_EVENT, RfbClient};
use crate::keysym::{
    chord_to_keysyms_with_shift, evdev_to_keysym, is_modifier_evdev, is_shift_evdev, x11,
};
use crate::{RfbError, RfbKeyEvent};

/// Lead/trail settle delay between pressing/releasing modifiers and primary keys in a chord.
const MODIFIER_SETTLE_DELAY: Duration = Duration::from_millis(8);

const fn is_modifier_keysym(keysym: u32) -> bool {
    matches!(
        keysym,
        x11::SHIFT_L
            | x11::SHIFT_R
            | x11::CONTROL_L
            | x11::CONTROL_R
            | x11::ALT_L
            | x11::ALT_R
            | x11::SUPER_L
            | x11::SUPER_R
    )
}

impl Drop for RfbClient {
    fn drop(&mut self) {
        if self.poisoned || (self.held_keysyms.is_empty() && self.pointer_state.button_mask == 0) {
            self.held_keysyms.clear();
            self.pointer_state.button_mask = 0;
            return;
        }
        let mut buf = Vec::with_capacity(self.held_keysyms.len() * 8 + 6);
        for &ks in self.held_keysyms.iter().rev() {
            buf.extend_from_slice(&encode_key_event(ks, false));
        }
        if self.pointer_state.button_mask != 0 {
            let (cx, cy) = self.clamp_coords(
                u32::from(self.pointer_state.x),
                u32::from(self.pointer_state.y),
            );
            buf.extend_from_slice(&encode_pointer_event(0, cx, cy));
        }
        // Non-blocking best-effort flush directly to the OS loopback socket buffer so a dropped
        // or cancelled session never leaves stuck modifiers or pressed mouse buttons.
        let _ = self.reader.get_ref().try_write(&buf);
        self.held_keysyms.clear();
        self.pointer_state.button_mask = 0;
    }
}

impl RfbClient {
    /// Send a single RFB `KeyEvent` (type 4) and update held-keysym tracking.
    pub async fn send_key_event(&mut self, keysym: u32, down: bool) -> Result<(), RfbError> {
        let frame = encode_key_event(keysym, down);
        self.write_and_flush(&frame).await?;
        self.record_key_state(keysym, down);
        Ok(())
    }

    /// Send an explicit sequence of RFB `KeyEvent`s in order, updating held-keysym tracking.
    pub async fn send_key_events(&mut self, events: &[RfbKeyEvent]) -> Result<(), RfbError> {
        if events.is_empty() {
            return Ok(());
        }
        let mut buf = Vec::with_capacity(events.len() * 8);
        for ev in events {
            buf.extend_from_slice(&encode_key_event(ev.keysym, ev.down));
        }
        self.write_and_flush(&buf).await?;
        for ev in events {
            self.record_key_state(ev.keysym, ev.down);
        }
        Ok(())
    }

    /// Press a simultaneous Linux evdev key chord (`VIR_KEYCODE_SET_LINUX`) in modifier-first order,
    /// hold for `hold`, and release in reverse order.
    ///
    /// If any write fails mid-chord, any keysyms already pressed are immediately released on a
    /// best-effort basis so modifiers never stick.
    pub async fn send_key_chord(
        &mut self,
        evdev_codes: &[u32],
        hold: Duration,
    ) -> Result<(), RfbError> {
        if evdev_codes.is_empty() {
            return Ok(());
        }
        let keysyms = chord_to_keysyms_with_shift(evdev_codes, self.is_shift_held())?;
        let mod_count = keysyms
            .iter()
            .take_while(|&&ks| is_modifier_keysym(ks))
            .count();

        if !hold.is_zero() && mod_count > 0 && mod_count < keysyms.len() {
            let mod_settle = MODIFIER_SETTLE_DELAY.min(hold);
            let mut pressed_mods = Vec::with_capacity(mod_count);
            for &ks in &keysyms[..mod_count] {
                let already_held = self.held_keysyms.contains(&ks);
                if let Err(err) = self.send_key_event(ks, true).await {
                    let _ = self.release_keysyms_reverse(&pressed_mods).await;
                    return Err(err);
                }
                if !already_held {
                    pressed_mods.push(ks);
                }
            }

            tokio::time::sleep(mod_settle).await;

            let mut pressed_keys = Vec::with_capacity(keysyms.len() - mod_count);
            for &ks in &keysyms[mod_count..] {
                let already_held = self.held_keysyms.contains(&ks);
                if let Err(err) = self.send_key_event(ks, true).await {
                    let _ = self.release_keysyms_reverse(&pressed_keys).await;
                    let _ = self.release_keysyms_reverse(&pressed_mods).await;
                    return Err(err);
                }
                if !already_held {
                    pressed_keys.push(ks);
                }
            }

            tokio::time::sleep(hold).await;

            self.release_keysyms_reverse(&pressed_keys).await?;
            if !pressed_mods.is_empty() {
                tokio::time::sleep(mod_settle).await;
                self.release_keysyms_reverse(&pressed_mods).await?;
            }
            return Ok(());
        }

        let mut pressed_here = Vec::with_capacity(keysyms.len());

        for &ks in &keysyms {
            let already_held = self.held_keysyms.contains(&ks);
            if let Err(err) = self.send_key_event(ks, true).await {
                let _ = self.release_keysyms_reverse(&pressed_here).await;
                return Err(err);
            }
            if !already_held {
                pressed_here.push(ks);
            }
        }

        if !hold.is_zero() {
            tokio::time::sleep(hold).await;
        }

        self.release_keysyms_reverse(&pressed_here).await
    }

    /// Send a sequence of Linux evdev key chords with per-chord `hold` and inter-chord `delay`.
    pub async fn send_key_sequence(
        &mut self,
        chords: &[Vec<u32>],
        hold: Duration,
        delay: Duration,
    ) -> Result<(), RfbError> {
        for (idx, chord) in chords.iter().enumerate() {
            self.send_key_chord(chord, hold).await?;
            if !delay.is_zero() && idx + 1 < chords.len() {
                tokio::time::sleep(delay).await;
            }
        }
        Ok(())
    }

    /// Execute a sequence of [`KeyChordStep`]s (`Press`, `Down`, `Up`, `Hold`) with per-step
    /// optional delays (falling back to `default_delay`) and held-keysym tracking.
    pub async fn send_key_chord_steps(
        &mut self,
        steps: &[KeyChordStep],
        default_hold: Duration,
        default_delay: Duration,
    ) -> Result<(), RfbError> {
        // Pre-validate every step's evdev keycodes before writing anything on the wire so a
        // later invalid step cannot leave earlier `Down` steps stuck held.
        for step in steps {
            for &kc in &step.keycodes {
                if evdev_to_keysym(kc, false).is_none() {
                    return Err(RfbError::InvalidInput(format!(
                        "unsupported Linux evdev keycode {kc} for RFB key injection"
                    )));
                }
            }
        }
        for (idx, step) in steps.iter().enumerate() {
            if !step.keycodes.is_empty() {
                match step.action {
                    KeyAction::Press => {
                        self.send_key_chord(&step.keycodes, default_hold).await?;
                    }
                    KeyAction::Hold { hold_ms } => {
                        self.send_key_chord(
                            &step.keycodes,
                            Duration::from_millis(u64::from(hold_ms)),
                        )
                        .await?;
                    }
                    KeyAction::Down => {
                        let keysyms =
                            chord_to_keysyms_with_shift(&step.keycodes, self.is_shift_held())?;
                        let mut pressed_here = Vec::with_capacity(keysyms.len());
                        for &ks in &keysyms {
                            if let Err(err) = self.send_key_event(ks, true).await {
                                let _ = self.release_keysyms_reverse(&pressed_here).await;
                                return Err(err);
                            }
                            pressed_here.push(ks);
                        }
                    }
                    KeyAction::Up => {
                        let keysyms = self.resolve_release_keysyms(&step.keycodes)?;
                        self.release_keysyms_reverse(&keysyms).await?;
                    }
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
        Ok(())
    }

    /// Release all currently held keysyms in reverse order.
    pub async fn release_all_keys(&mut self) -> Result<(), RfbError> {
        if self.held_keysyms.is_empty() {
            return Ok(());
        }
        let mut buf = Vec::with_capacity(self.held_keysyms.len() * 8);
        for &ks in self.held_keysyms.iter().rev() {
            buf.extend_from_slice(&encode_key_event(ks, false));
        }
        self.write_and_flush(&buf).await?;
        self.held_keysyms.clear();
        Ok(())
    }

    /// Release all held keysyms and any held mouse buttons at the current pointer coordinates
    /// in a single batched write/flush.
    pub async fn release_all_inputs(&mut self) -> Result<(), RfbError> {
        let release_ptr = self.pointer_state.button_mask != 0;
        if self.held_keysyms.is_empty() && !release_ptr {
            return Ok(());
        }
        let mut buf =
            Vec::with_capacity(self.held_keysyms.len() * 8 + if release_ptr { 6 } else { 0 });
        for &ks in self.held_keysyms.iter().rev() {
            buf.extend_from_slice(&encode_key_event(ks, false));
        }
        let clamped_ptr = if release_ptr {
            let (cx, cy) = self.clamp_coords(
                u32::from(self.pointer_state.x),
                u32::from(self.pointer_state.y),
            );
            buf.extend_from_slice(&encode_pointer_event(0, cx, cy));
            Some((cx, cy))
        } else {
            None
        };
        self.write_and_flush(&buf).await?;
        self.held_keysyms.clear();
        if let Some((cx, cy)) = clamped_ptr {
            self.pointer_state.x = cx;
            self.pointer_state.y = cy;
            self.pointer_state.button_mask = 0;
        }
        Ok(())
    }

    async fn release_keysyms_reverse(&mut self, keysyms: &[u32]) -> Result<(), RfbError> {
        if keysyms.is_empty() {
            return Ok(());
        }
        let mut buf = Vec::with_capacity(keysyms.len() * 8);
        for &ks in keysyms.iter().rev() {
            buf.extend_from_slice(&encode_key_event(ks, false));
        }
        self.write_and_flush(&buf).await?;
        for &ks in keysyms.iter().rev() {
            self.record_key_state(ks, false);
        }
        Ok(())
    }

    fn is_shift_held(&self) -> bool {
        self.held_keysyms
            .iter()
            .any(|&ks| ks == x11::SHIFT_L || ks == x11::SHIFT_R)
    }

    /// Resolve the keysyms to release for an `Up` step, honoring whichever shifted or unshifted
    /// variant is actually held in `self.held_keysyms` so split `Down`/`Up` sequences never leave
    /// a shifted keysym stuck even if Shift was released first.
    ///
    /// Returned in modifier-first order so [`Self::release_keysyms_reverse`] releases non-modifier
    /// keys before modifiers.
    fn resolve_release_keysyms(&self, evdev_codes: &[u32]) -> Result<Vec<u32>, RfbError> {
        let shift_held = self.is_shift_held() || evdev_codes.iter().copied().any(is_shift_evdev);
        let mut modifiers = Vec::new();
        let mut keys = Vec::new();

        for &kc in evdev_codes {
            let Some(unshifted) = evdev_to_keysym(kc, false) else {
                return Err(RfbError::InvalidInput(format!(
                    "unsupported Linux evdev keycode {kc} for RFB key injection"
                )));
            };
            let shifted = evdev_to_keysym(kc, true).unwrap_or(unshifted);
            let target = if is_modifier_evdev(kc) {
                &mut modifiers
            } else {
                &mut keys
            };
            if unshifted == shifted {
                if !target.contains(&unshifted) {
                    target.push(unshifted);
                }
            } else {
                let unshifted_held = self.held_keysyms.contains(&unshifted);
                let shifted_held = self.held_keysyms.contains(&shifted);
                match (shifted_held, unshifted_held) {
                    (true, true) => {
                        if !target.contains(&shifted) {
                            target.push(shifted);
                        }
                        if !target.contains(&unshifted) {
                            target.push(unshifted);
                        }
                    }
                    (true, false) => {
                        if !target.contains(&shifted) {
                            target.push(shifted);
                        }
                    }
                    (false, true) => {
                        if !target.contains(&unshifted) {
                            target.push(unshifted);
                        }
                    }
                    (false, false) => {
                        let fallback = if shift_held { shifted } else { unshifted };
                        if !target.contains(&fallback) {
                            target.push(fallback);
                        }
                    }
                }
            }
        }

        modifiers.extend(keys);
        Ok(modifiers)
    }

    fn record_key_state(&mut self, keysym: u32, down: bool) {
        if down {
            if !self.held_keysyms.contains(&keysym) {
                self.held_keysyms.push(keysym);
            }
        } else {
            self.held_keysyms.retain(|&k| k != keysym);
        }
    }
}

/// Encode an 8-byte RFB `KeyEvent` (message type 4).
pub const fn encode_key_event(keysym: u32, down: bool) -> [u8; 8] {
    let ks = keysym.to_be_bytes();
    [MSG_KEY_EVENT, down as u8, 0, 0, ks[0], ks[1], ks[2], ks[3]]
}
