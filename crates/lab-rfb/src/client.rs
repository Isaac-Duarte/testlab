//! Async loopback RFB 3.8 TCP client for framebuffer capture and HID input injection.

use std::net::SocketAddr;
use std::time::Duration;

use lab_core::mouse::TABLET_MAX;
use lab_core::{KeyAction, KeyChordStep, MouseButton, MouseInputEvent, MouseStep};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpStream;

use super::auth::{SecurityType, select_security_type, vnc_des_encrypt_challenge};
use super::frame::{PixelFormat, Rect, RgbFrame, blit_raw_rect};
use super::keysym::chord_to_keysyms;
use super::{
    MAX_DESKTOP_NAME_LEN, MAX_FRAMEBUFFER_DIM, MAX_SERVER_CUT_TEXT_LEN, RFB_VERSION_3_3,
    RFB_VERSION_3_7, RFB_VERSION_3_8, RfbError, RfbKeyEvent, RfbMouseAction, RfbPointerState,
    button_mask,
};

// Client-to-server RFB message types (RFC 6143 §7.5).
const MSG_SET_PIXEL_FORMAT: u8 = 0;
const MSG_SET_ENCODINGS: u8 = 2;
const MSG_FRAMEBUFFER_UPDATE_REQUEST: u8 = 3;
const MSG_KEY_EVENT: u8 = 4;
const MSG_POINTER_EVENT: u8 = 5;

// Server-to-client RFB message types (RFC 6143 §7.6).
const SRV_FRAMEBUFFER_UPDATE: u8 = 0;
const SRV_SET_COLOUR_MAP_ENTRIES: u8 = 1;
const SRV_BELL: u8 = 2;
const SRV_SERVER_CUT_TEXT: u8 = 3;

// RFB encodings (RFC 6143 §7.7 / §7.8).
const ENCODING_RAW: i32 = 0;
const ENCODING_DESKTOP_SIZE: i32 = -223;

/// Default per-operation RFB I/O timeout.
pub const DEFAULT_RFB_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// Pure-Rust loopback RFB 3.8 client with held-modifier & mouse button RAII cleanup.
pub struct RfbClient {
    reader: BufReader<TcpStream>,
    width: u16,
    height: u16,
    pixel_format: PixelFormat,
    desktop_name: String,
    io_timeout: Duration,
    pointer_state: RfbPointerState,
    held_keysyms: Vec<u32>,
}

impl std::fmt::Debug for RfbClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RfbClient")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("desktop_name", &self.desktop_name)
            .field("pointer_state", &self.pointer_state)
            .field("held_keys_count", &self.held_keysyms.len())
            .finish_non_exhaustive()
    }
}

impl Drop for RfbClient {
    fn drop(&mut self) {
        if self.held_keysyms.is_empty() && self.pointer_state.button_mask == 0 {
            return;
        }
        let mut buf = Vec::with_capacity(self.held_keysyms.len() * 8 + 6);
        for &ks in self.held_keysyms.iter().rev() {
            buf.extend_from_slice(&encode_key_event(ks, false));
        }
        if self.pointer_state.button_mask != 0 {
            buf.extend_from_slice(&encode_pointer_event(
                0,
                self.pointer_state.x,
                self.pointer_state.y,
            ));
        }
        // Non-blocking best-effort flush directly to the OS loopback socket buffer so a dropped
        // or cancelled session never leaves stuck modifiers or pressed mouse buttons.
        let _ = self.reader.get_ref().try_write(&buf);
        self.held_keysyms.clear();
        self.pointer_state.button_mask = 0;
    }
}

impl RfbClient {
    /// Connect to a local loopback RFB 3.8 server and complete handshake, authentication,
    /// `SetPixelFormat` (`BGRA32` LE), and `SetEncodings` (`Raw`, `DesktopSize`).
    ///
    /// Strictly refuses non-loopback addresses (`!addr.ip().is_loopback()`) as zero-SSRF defense.
    pub async fn connect_loopback(
        addr: SocketAddr,
        password: Option<&str>,
        timeout: Duration,
    ) -> Result<Self, RfbError> {
        if !addr.ip().is_loopback() {
            return Err(RfbError::NonLoopback(addr));
        }
        let stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
            .await
            .map_err(|_| RfbError::Timeout(format!("connecting to loopback RFB {addr}")))??;
        let _ = stream.set_nodelay(true);

        tokio::time::timeout(timeout, Self::handshake(stream, password, timeout))
            .await
            .map_err(|_| RfbError::Timeout(format!("RFB handshake with {addr}")))?
    }

    async fn handshake(
        stream: TcpStream,
        password: Option<&str>,
        io_timeout: Duration,
    ) -> Result<Self, RfbError> {
        let mut reader = BufReader::new(stream);

        // 1. ProtocolVersion handshake (12 bytes: "RFB XXX.YYY\n").
        let mut banner = [0u8; 12];
        reader.read_exact(&mut banner).await?;
        let (major, minor) = parse_rfb_version(&banner)?;
        if major < 3 || (major == 3 && minor < 3) {
            return Err(RfbError::Protocol(format!(
                "unsupported RFB protocol version {major}.{minor}"
            )));
        }
        let (client_banner, negotiated_minor) = if major > 3 || minor >= 8 {
            (RFB_VERSION_3_8, 8u16)
        } else if minor >= 7 {
            (RFB_VERSION_3_7, 7u16)
        } else {
            (RFB_VERSION_3_3, 3u16)
        };
        reader.get_mut().write_all(client_banner).await?;
        reader.get_mut().flush().await?;

        // 2. Security negotiation & authentication.
        let has_password = password.is_some_and(|p| !p.is_empty());
        let chosen = if negotiated_minor >= 7 {
            let count = reader.read_u8().await?;
            if count == 0 {
                let reason = read_rfb_string(&mut reader, 4096).await?;
                return Err(RfbError::AuthFailed(reason));
            }
            let mut offered = vec![0u8; usize::from(count)];
            reader.read_exact(&mut offered).await?;
            let Some(sec) = select_security_type(&offered, has_password) else {
                let labels: Vec<String> = offered
                    .iter()
                    .map(|&id| format!("{id} ({})", SecurityType::describe_wire_id(id)))
                    .collect();
                return Err(RfbError::AuthFailed(format!(
                    "server offered no supported RFB security types (offered: [{}])",
                    labels.join(", ")
                )));
            };
            reader.get_mut().write_all(&[sec.wire_id()]).await?;
            reader.get_mut().flush().await?;
            sec
        } else {
            // RFB 3.3: server sends a single 32-bit security type directly.
            let sec_id = reader.read_u32().await?;
            match sec_id {
                0 => {
                    let reason = read_rfb_string(&mut reader, 4096).await?;
                    return Err(RfbError::AuthFailed(reason));
                }
                1 => SecurityType::None,
                2 => SecurityType::VncAuth,
                other => {
                    return Err(RfbError::AuthFailed(format!(
                        "RFB 3.3 server selected unsupported security type {other}"
                    )));
                }
            }
        };

        if chosen == SecurityType::VncAuth {
            let mut challenge = [0u8; 16];
            reader.read_exact(&mut challenge).await?;
            let response = vnc_des_encrypt_challenge(password.unwrap_or("").as_bytes(), &challenge);
            reader.get_mut().write_all(&response).await?;
            reader.get_mut().flush().await?;
        }

        // SecurityResult: always present in 3.8; present for VncAuth in 3.3/3.7.
        if negotiated_minor >= 8 || chosen == SecurityType::VncAuth {
            let result = reader.read_u32().await?;
            if result != 0 {
                let reason = if negotiated_minor >= 8 {
                    read_rfb_string(&mut reader, 4096)
                        .await
                        .unwrap_or_else(|_| format!("status code {result}"))
                } else {
                    format!("status code {result}")
                };
                return Err(RfbError::AuthFailed(reason));
            }
        }

        // 3. ClientInit: shared-flag = 1 so we never disconnect a human Guacamole viewer.
        reader.get_mut().write_all(&[1u8]).await?;
        reader.get_mut().flush().await?;

        // 4. ServerInit.
        let width = reader.read_u16().await?;
        let height = reader.read_u16().await?;
        validate_dimensions(width, height)?;

        let mut pf_wire = [0u8; 16];
        reader.read_exact(&mut pf_wire).await?;
        let _server_pf = PixelFormat::from_wire(&pf_wire);

        let desktop_name = read_rfb_string(&mut reader, MAX_DESKTOP_NAME_LEN).await?;

        // 5. Request clean 32-bit BGRA little-endian pixel format & Raw + DesktopSize encodings.
        let desired_pf = PixelFormat::bgra32_le();
        let mut init_msgs = Vec::with_capacity(20 + 12);
        init_msgs.push(MSG_SET_PIXEL_FORMAT);
        init_msgs.extend_from_slice(&[0u8; 3]);
        init_msgs.extend_from_slice(&desired_pf.to_wire());

        init_msgs.push(MSG_SET_ENCODINGS);
        init_msgs.push(0u8);
        init_msgs.extend_from_slice(&2u16.to_be_bytes());
        init_msgs.extend_from_slice(&ENCODING_RAW.to_be_bytes());
        init_msgs.extend_from_slice(&ENCODING_DESKTOP_SIZE.to_be_bytes());

        reader.get_mut().write_all(&init_msgs).await?;
        reader.get_mut().flush().await?;

        Ok(Self {
            reader,
            width,
            height,
            pixel_format: desired_pf,
            desktop_name,
            io_timeout,
            pointer_state: RfbPointerState::default(),
            held_keysyms: Vec::new(),
        })
    }

    /// Current framebuffer dimensions `(width, height)` in pixels.
    pub const fn framebuffer_dimensions(&self) -> (u32, u32) {
        (self.width as u32, self.height as u32)
    }

    /// Server-advertised desktop name from `ServerInit`.
    pub fn desktop_name(&self) -> &str {
        &self.desktop_name
    }

    /// Active wire [`PixelFormat`] requested from the server.
    pub const fn pixel_format(&self) -> PixelFormat {
        self.pixel_format
    }

    /// Last sent pointer coordinates and button bitmask.
    pub const fn pointer_state(&self) -> RfbPointerState {
        self.pointer_state
    }

    /// Currently held X11 keysyms (pressed without a matching release yet).
    pub fn held_keysyms(&self) -> &[u32] {
        &self.held_keysyms
    }

    /// Override per-operation I/O timeout.
    pub const fn set_io_timeout(&mut self, timeout: Duration) {
        self.io_timeout = timeout;
    }

    /// Capture one complete framebuffer via non-incremental `FramebufferUpdateRequest` (Raw
    /// encoding) and return tightly packed 8-bit RGB raster data.
    pub async fn capture_rgb_frame(&mut self) -> Result<RgbFrame, RfbError> {
        let timeout = self.io_timeout;
        tokio::time::timeout(timeout, self.capture_rgb_frame_inner())
            .await
            .map_err(|_| RfbError::Timeout("waiting for RFB FramebufferUpdate".into()))?
    }

    async fn capture_rgb_frame_inner(&mut self) -> Result<RgbFrame, RfbError> {
        self.send_framebuffer_update_request(false).await?;

        let mut fb_w = self.width;
        let mut fb_h = self.height;
        let mut rgb = alloc_rgb_buffer(fb_w, fb_h)?;
        let mut coverage = PixelCoverage::new(fb_w, fb_h);
        let Some(bpp) = self.pixel_format.bytes_per_pixel() else {
            return Err(RfbError::Protocol("invalid client pixel format".into()));
        };

        loop {
            let msg_type = self.reader.read_u8().await?;
            match msg_type {
                SRV_FRAMEBUFFER_UPDATE => {
                    let _pad = self.reader.read_u8().await?;
                    let rect_count = self.reader.read_u16().await?;
                    let mut resized = false;

                    for _ in 0..rect_count {
                        let x = self.reader.read_u16().await?;
                        let y = self.reader.read_u16().await?;
                        let w = self.reader.read_u16().await?;
                        let h = self.reader.read_u16().await?;
                        let encoding = self.reader.read_i32().await?;

                        match encoding {
                            ENCODING_RAW => {
                                let byte_len = usize::from(w)
                                    .checked_mul(usize::from(h))
                                    .and_then(|n| n.checked_mul(bpp))
                                    .ok_or_else(|| {
                                        RfbError::Protocol("RFB raw rect size overflow".into())
                                    })?;
                                let mut raw = vec![0u8; byte_len];
                                self.reader.read_exact(&mut raw).await?;
                                let rect = Rect {
                                    x,
                                    y,
                                    width: w,
                                    height: h,
                                };
                                blit_raw_rect(&mut rgb, fb_w, fb_h, rect, self.pixel_format, &raw)?;
                                coverage.mark_rect(rect);
                            }
                            ENCODING_DESKTOP_SIZE => {
                                validate_dimensions(w, h)?;
                                self.width = w;
                                self.height = h;
                                fb_w = w;
                                fb_h = h;
                                rgb = alloc_rgb_buffer(fb_w, fb_h)?;
                                coverage = PixelCoverage::new(fb_w, fb_h);
                                resized = true;
                            }
                            other => {
                                return Err(RfbError::Protocol(format!(
                                    "server sent unrequested RFB encoding {other}"
                                )));
                            }
                        }
                    }

                    if resized {
                        self.send_framebuffer_update_request(false).await?;
                        continue;
                    }
                    if coverage.is_complete() {
                        return Ok(RgbFrame {
                            width: u32::from(fb_w),
                            height: u32::from(fb_h),
                            rgb,
                        });
                    }
                }
                SRV_SET_COLOUR_MAP_ENTRIES => {
                    let _pad = self.reader.read_u8().await?;
                    let _first = self.reader.read_u16().await?;
                    let count = usize::from(self.reader.read_u16().await?);
                    drain_exact(&mut self.reader, count * 6).await?;
                }
                SRV_BELL => {}
                SRV_SERVER_CUT_TEXT => {
                    let mut pad = [0u8; 3];
                    self.reader.read_exact(&mut pad).await?;
                    let len = self.reader.read_u32().await? as usize;
                    if len > MAX_SERVER_CUT_TEXT_LEN {
                        return Err(RfbError::Protocol(format!(
                            "ServerCutText length {len} exceeds cap {MAX_SERVER_CUT_TEXT_LEN}"
                        )));
                    }
                    drain_exact(&mut self.reader, len).await?;
                }
                other => {
                    return Err(RfbError::Protocol(format!(
                        "unexpected RFB server message type {other}"
                    )));
                }
            }
        }
    }

    /// Capture one complete framebuffer and encode it as a standard 8-bit RGB PNG.
    pub async fn capture_png(&mut self) -> Result<Vec<u8>, RfbError> {
        let frame = self.capture_rgb_frame().await?;
        frame.to_png()
    }

    async fn send_framebuffer_update_request(&mut self, incremental: bool) -> Result<(), RfbError> {
        let mut req = [0u8; 10];
        req[0] = MSG_FRAMEBUFFER_UPDATE_REQUEST;
        req[1] = u8::from(incremental);
        req[2..4].copy_from_slice(&0u16.to_be_bytes());
        req[4..6].copy_from_slice(&0u16.to_be_bytes());
        req[6..8].copy_from_slice(&self.width.to_be_bytes());
        req[8..10].copy_from_slice(&self.height.to_be_bytes());
        self.write_and_flush(&req).await
    }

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
        let keysyms = chord_to_keysyms(evdev_codes)?;
        let mut pressed_here = Vec::with_capacity(keysyms.len());

        for &ks in &keysyms {
            if let Err(err) = self.send_key_event(ks, true).await {
                let _ = self.release_keysyms_reverse(&pressed_here).await;
                return Err(err);
            }
            pressed_here.push(ks);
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
                        let keysyms = chord_to_keysyms(&step.keycodes)?;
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
                        let keysyms = chord_to_keysyms(&step.keycodes)?;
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
        let held = std::mem::take(&mut self.held_keysyms);
        if held.is_empty() {
            return Ok(());
        }
        let mut buf = Vec::with_capacity(held.len() * 8);
        for &ks in held.iter().rev() {
            buf.extend_from_slice(&encode_key_event(ks, false));
        }
        self.write_and_flush(&buf).await
    }

    /// Release all held keysyms and any held mouse buttons at the current pointer coordinates.
    pub async fn release_all_inputs(&mut self) -> Result<(), RfbError> {
        let key_res = self.release_all_keys().await;
        let ptr_res = if self.pointer_state.button_mask != 0 {
            self.send_pointer_event(0, self.pointer_state.x, self.pointer_state.y)
                .await
        } else {
            Ok(())
        };
        key_res.and(ptr_res)
    }

    /// Send a single raw RFB `PointerEvent` (type 5) with `(x, y)` clamped to the framebuffer.
    pub async fn send_pointer_event(
        &mut self,
        button_mask_bits: u8,
        x: u16,
        y: u16,
    ) -> Result<(), RfbError> {
        let (cx, cy) = self.clamp_coords(u32::from(x), u32::from(y));
        let frame = encode_pointer_event(button_mask_bits, cx, cy);
        self.write_and_flush(&frame).await?;
        self.pointer_state = RfbPointerState {
            x: cx,
            y: cy,
            button_mask: button_mask_bits,
        };
        Ok(())
    }

    /// Deliver a batch of [`MouseInputEvent`]s (`0..=32767` tablet space and mouse buttons / wheel
    /// ticks) as RFB `PointerEvent` wire frames, preserving pointer position and button state across
    /// calls.
    pub async fn send_mouse_events(&mut self, events: &[MouseInputEvent]) -> Result<(), RfbError> {
        if events.is_empty() {
            return Ok(());
        }
        let mut state = self.pointer_state;
        let mut buf = Vec::with_capacity(events.len() * 6);
        for ev in events {
            match *ev {
                MouseInputEvent::AbsMove { x, y } => {
                    state.x = tablet_to_pixel(x, self.width);
                    state.y = tablet_to_pixel(y, self.height);
                }
                MouseInputEvent::Button { button, down } => {
                    let bit = mouse_button_to_rfb_bit(button);
                    if down {
                        state.button_mask |= bit;
                    } else {
                        state.button_mask &= !bit;
                    }
                }
            }
            buf.extend_from_slice(&encode_pointer_event(state.button_mask, state.x, state.y));
        }
        self.write_and_flush(&buf).await?;
        self.pointer_state = state;
        Ok(())
    }

    /// Execute a sequence of [`MouseStep`]s, honoring each step's optional post-step `dwell_ms`.
    pub async fn send_mouse_steps(&mut self, steps: &[MouseStep]) -> Result<(), RfbError> {
        for step in steps {
            if !step.events.is_empty() {
                self.send_mouse_events(&step.events).await?;
            }
            if let Some(dwell_ms) = step.dwell_ms
                && dwell_ms > 0
            {
                tokio::time::sleep(Duration::from_millis(u64::from(dwell_ms))).await;
            }
        }
        Ok(())
    }

    /// Execute a high-level pixel-space [`RfbMouseAction`] (`Move`, `Click`, `DoubleClick`,
    /// `TripleClick`, `RightClick`, `MiddleClick`, `ButtonDown`, `ButtonUp`, `Drag`, `Scroll`).
    ///
    /// All coordinates are clamped to `0..framebuffer_width` and `0..framebuffer_height`.
    pub async fn send_mouse_action(&mut self, action: &RfbMouseAction) -> Result<(), RfbError> {
        match *action {
            RfbMouseAction::Move { x, y } => {
                let (cx, cy) = self.clamp_coords(x, y);
                self.send_pointer_event(self.pointer_state.button_mask, cx, cy)
                    .await
            }
            RfbMouseAction::Click { x, y, button, hold } => {
                self.click_at(x, y, button.mask(), hold).await
            }
            RfbMouseAction::RightClick { x, y, hold } => {
                self.click_at(x, y, button_mask::RIGHT, hold).await
            }
            RfbMouseAction::MiddleClick { x, y, hold } => {
                self.click_at(x, y, button_mask::MIDDLE, hold).await
            }
            RfbMouseAction::DoubleClick { x, y, hold, gap } => {
                self.click_at(x, y, button_mask::LEFT, hold).await?;
                if !gap.is_zero() {
                    tokio::time::sleep(gap).await;
                }
                self.click_at(x, y, button_mask::LEFT, hold).await
            }
            RfbMouseAction::TripleClick { x, y, hold, gap } => {
                for i in 0..3 {
                    self.click_at(x, y, button_mask::LEFT, hold).await?;
                    if i < 2 && !gap.is_zero() {
                        tokio::time::sleep(gap).await;
                    }
                }
                Ok(())
            }
            RfbMouseAction::ButtonDown { x, y, button } => {
                let (cx, cy) = self.clamp_coords(x, y);
                let mask = self.pointer_state.button_mask | button.mask();
                self.send_pointer_event(mask, cx, cy).await
            }
            RfbMouseAction::ButtonUp { x, y, button } => {
                let (cx, cy) = self.clamp_coords(x, y);
                let mask = self.pointer_state.button_mask & !button.mask();
                self.send_pointer_event(mask, cx, cy).await
            }
            RfbMouseAction::Drag {
                from_x,
                from_y,
                to_x,
                to_y,
                button,
                steps,
                dwell,
                step_delay,
                release_dwell,
            } => {
                let (sx, sy) = self.clamp_coords(from_x, from_y);
                let (ex, ey) = self.clamp_coords(to_x, to_y);
                let base_mask = self.pointer_state.button_mask;
                let drag_mask = base_mask | button.mask();
                let steps = steps.max(1);

                // Move to start, press button, dwell before dragging.
                self.send_pointer_event(base_mask, sx, sy).await?;
                self.send_pointer_event(drag_mask, sx, sy).await?;
                if !dwell.is_zero() {
                    tokio::time::sleep(dwell).await;
                }

                // Interpolate smoothly from start to target; release button on any failure.
                for step in 1..=steps {
                    let ix = interpolate_u16(sx, ex, step, steps);
                    let iy = interpolate_u16(sy, ey, step, steps);
                    if let Err(err) = self.send_pointer_event(drag_mask, ix, iy).await {
                        let _ = self
                            .send_pointer_event(
                                base_mask,
                                self.pointer_state.x,
                                self.pointer_state.y,
                            )
                            .await;
                        return Err(err);
                    }
                    if step < steps && !step_delay.is_zero() {
                        tokio::time::sleep(step_delay).await;
                    }
                }

                if !release_dwell.is_zero() {
                    tokio::time::sleep(release_dwell).await;
                }
                self.send_pointer_event(base_mask, ex, ey).await
            }
            RfbMouseAction::Scroll {
                x,
                y,
                delta_y,
                delta_x,
                step_delay,
            } => {
                let (cx, cy) = self.clamp_coords(x, y);
                let base_mask = self.pointer_state.button_mask;
                self.send_pointer_event(base_mask, cx, cy).await?;

                if delta_y != 0 {
                    let bit = if delta_y > 0 {
                        button_mask::WHEEL_UP
                    } else {
                        button_mask::WHEEL_DOWN
                    };
                    self.scroll_ticks(cx, cy, base_mask, bit, delta_y.unsigned_abs(), step_delay)
                        .await?;
                }
                if delta_x != 0 {
                    let bit = if delta_x > 0 {
                        button_mask::WHEEL_RIGHT
                    } else {
                        button_mask::WHEEL_LEFT
                    };
                    self.scroll_ticks(cx, cy, base_mask, bit, delta_x.unsigned_abs(), step_delay)
                        .await?;
                }
                Ok(())
            }
        }
    }

    async fn click_at(
        &mut self,
        x: u32,
        y: u32,
        btn_bit: u8,
        hold: Duration,
    ) -> Result<(), RfbError> {
        let (cx, cy) = self.clamp_coords(x, y);
        let base_mask = self.pointer_state.button_mask;
        self.send_pointer_event(base_mask, cx, cy).await?;
        self.send_pointer_event(base_mask | btn_bit, cx, cy).await?;
        if !hold.is_zero() {
            tokio::time::sleep(hold).await;
        }
        self.send_pointer_event(base_mask, cx, cy).await
    }

    async fn scroll_ticks(
        &mut self,
        cx: u16,
        cy: u16,
        base_mask: u8,
        wheel_bit: u8,
        ticks: u32,
        step_delay: Duration,
    ) -> Result<(), RfbError> {
        for i in 0..ticks {
            let mut batch = [0u8; 12];
            batch[0..6].copy_from_slice(&encode_pointer_event(base_mask | wheel_bit, cx, cy));
            batch[6..12].copy_from_slice(&encode_pointer_event(base_mask, cx, cy));
            self.write_and_flush(&batch).await?;
            self.pointer_state = RfbPointerState {
                x: cx,
                y: cy,
                button_mask: base_mask,
            };
            if i + 1 < ticks && !step_delay.is_zero() {
                tokio::time::sleep(step_delay).await;
            }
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
        let res = self.write_and_flush(&buf).await;
        for &ks in keysyms.iter().rev() {
            self.record_key_state(ks, false);
        }
        res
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

    fn clamp_coords(&self, x: u32, y: u32) -> (u16, u16) {
        let max_x = u32::from(self.width.saturating_sub(1));
        let max_y = u32::from(self.height.saturating_sub(1));
        (x.min(max_x) as u16, y.min(max_y) as u16)
    }

    async fn write_and_flush(&mut self, data: &[u8]) -> Result<(), RfbError> {
        let timeout = self.io_timeout;
        let stream = self.reader.get_mut();
        tokio::time::timeout(timeout, async {
            stream.write_all(data).await?;
            stream.flush().await
        })
        .await
        .map_err(|_| RfbError::Timeout("writing RFB message".into()))??;
        Ok(())
    }
}

/// Encode an 8-byte RFB `KeyEvent` (message type 4).
pub const fn encode_key_event(keysym: u32, down: bool) -> [u8; 8] {
    let ks = keysym.to_be_bytes();
    [MSG_KEY_EVENT, down as u8, 0, 0, ks[0], ks[1], ks[2], ks[3]]
}

/// Encode a 6-byte RFB `PointerEvent` (message type 5).
pub const fn encode_pointer_event(button_mask_bits: u8, x: u16, y: u16) -> [u8; 6] {
    let xb = x.to_be_bytes();
    let yb = y.to_be_bytes();
    [
        MSG_POINTER_EVENT,
        button_mask_bits,
        xb[0],
        xb[1],
        yb[0],
        yb[1],
    ]
}

/// Map a [`MouseButton`] to its RFB `PointerEvent` button bitmask bit.
pub const fn mouse_button_to_rfb_bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => button_mask::LEFT,
        MouseButton::Middle => button_mask::MIDDLE,
        MouseButton::Right => button_mask::RIGHT,
        MouseButton::WheelUp => button_mask::WHEEL_UP,
        MouseButton::WheelDown => button_mask::WHEEL_DOWN,
        MouseButton::WheelLeft => button_mask::WHEEL_LEFT,
        MouseButton::WheelRight => button_mask::WHEEL_RIGHT,
    }
}

/// Convert a QEMU USB tablet coordinate (`0..=32767`) back to a clamped RFB framebuffer pixel
/// coordinate (`0..fb_dim`). Exact inverse of [`lab_core::mouse::scale_to_tablet`].
pub const fn tablet_to_pixel(coord: u32, fb_dim: u16) -> u16 {
    if fb_dim <= 1 {
        return 0;
    }
    let clamped = if coord > TABLET_MAX {
        TABLET_MAX
    } else {
        coord
    };
    let max_idx = (fb_dim - 1) as u64;
    let scaled = (clamped as u64 * max_idx + (TABLET_MAX as u64) / 2) / (TABLET_MAX as u64);
    if scaled > max_idx {
        fb_dim - 1
    } else {
        scaled as u16
    }
}

fn interpolate_u16(start: u16, end: u16, step: u32, total_steps: u32) -> u16 {
    let s = i64::from(start);
    let e = i64::from(end);
    let val = s + (e - s) * i64::from(step) / i64::from(total_steps);
    val.clamp(0, i64::from(u16::MAX)) as u16
}

fn parse_rfb_version(banner: &[u8; 12]) -> Result<(u16, u16), RfbError> {
    if &banner[0..4] != b"RFB " || banner[7] != b'.' || banner[11] != b'\n' {
        return Err(RfbError::Protocol(format!(
            "invalid RFB server banner {:?}",
            String::from_utf8_lossy(banner)
        )));
    }
    let major = std::str::from_utf8(&banner[4..7])
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| RfbError::Protocol("non-numeric RFB major version".into()))?;
    let minor = std::str::from_utf8(&banner[8..11])
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| RfbError::Protocol("non-numeric RFB minor version".into()))?;
    Ok((major, minor))
}

fn validate_dimensions(width: u16, height: u16) -> Result<(), RfbError> {
    if width == 0 || height == 0 {
        return Err(RfbError::Protocol(format!(
            "RFB server reported empty framebuffer {width}x{height}"
        )));
    }
    if width > MAX_FRAMEBUFFER_DIM || height > MAX_FRAMEBUFFER_DIM {
        return Err(RfbError::Protocol(format!(
            "RFB framebuffer {width}x{height} exceeds maximum {MAX_FRAMEBUFFER_DIM}x{MAX_FRAMEBUFFER_DIM}"
        )));
    }
    Ok(())
}

fn alloc_rgb_buffer(width: u16, height: u16) -> Result<Vec<u8>, RfbError> {
    let bytes = usize::from(width)
        .checked_mul(usize::from(height))
        .and_then(|n| n.checked_mul(3))
        .ok_or_else(|| RfbError::Protocol("RFB framebuffer RGB buffer overflow".into()))?;
    Ok(vec![0u8; bytes])
}

async fn read_rfb_string(
    reader: &mut BufReader<TcpStream>,
    max_len: usize,
) -> Result<String, RfbError> {
    let len = reader.read_u32().await? as usize;
    if len > max_len {
        return Err(RfbError::Protocol(format!(
            "RFB string length {len} exceeds limit {max_len}"
        )));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn drain_exact(
    reader: &mut BufReader<TcpStream>,
    mut remaining: usize,
) -> Result<(), RfbError> {
    let mut scratch = [0u8; 4096];
    while remaining > 0 {
        let take = remaining.min(scratch.len());
        reader.read_exact(&mut scratch[..take]).await?;
        remaining -= take;
    }
    Ok(())
}

/// Tracks full-framebuffer pixel coverage across one or more tiled `FramebufferUpdate` rectangles.
struct PixelCoverage {
    width: usize,
    height: usize,
    total_pixels: usize,
    covered_pixels: usize,
    full: bool,
    /// Lazily allocated bitset used only when a server splits the frame into multiple tiles.
    bits: Vec<u64>,
}

impl PixelCoverage {
    fn new(width: u16, height: u16) -> Self {
        let w = usize::from(width);
        let h = usize::from(height);
        Self {
            width: w,
            height: h,
            total_pixels: w * h,
            covered_pixels: 0,
            full: false,
            bits: Vec::new(),
        }
    }

    const fn is_complete(&self) -> bool {
        self.full || self.covered_pixels >= self.total_pixels
    }

    fn mark_rect(&mut self, rect: Rect) {
        if self.full || rect.width == 0 || rect.height == 0 {
            return;
        }
        let rx = usize::from(rect.x);
        let ry = usize::from(rect.y);
        let rw = usize::from(rect.width);
        let rh = usize::from(rect.height);
        if rx == 0 && ry == 0 && rw == self.width && rh == self.height {
            self.full = true;
            self.covered_pixels = self.total_pixels;
            return;
        }
        if self.bits.is_empty() {
            self.bits = vec![0u64; self.total_pixels.div_ceil(64)];
        }
        for row in ry..ry + rh {
            let base = row * self.width + rx;
            for col in 0..rw {
                let idx = base + col;
                let word = idx / 64;
                let mask = 1u64 << (idx % 64);
                if (self.bits[word] & mask) == 0 {
                    self.bits[word] |= mask;
                    self.covered_pixels += 1;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use lab_core::keymap::code;
    use lab_core::mouse::{png_dimensions, scale_to_tablet};
    use tokio::net::TcpListener;

    use super::*;
    use crate::RfbMouseButton;
    use crate::keysym::x11;

    /// Configurable loopback RFB 3.8 mock server for unit tests.
    struct MockRfbConfig {
        require_password: Option<String>,
        width: u16,
        height: u16,
        /// Pixel data in client-requested `PixelFormat::bgra32_le()` (4 bytes/pixel).
        bgra_pixels: Vec<u8>,
        /// Split the framebuffer response into 2 horizontal tiles when true.
        split_tiles: bool,
        /// Optional resize sent via `DesktopSize` pseudo-encoding before the real frame.
        resize_on_first_update: Option<(u16, u16, Vec<u8>)>,
    }

    #[derive(Debug, Default)]
    struct RecordedInputs {
        key_events: Vec<(bool, u32)>,
        pointer_events: Vec<(u8, u16, u16)>,
    }

    async fn spawn_mock_rfb(cfg: MockRfbConfig) -> (SocketAddr, Arc<Mutex<RecordedInputs>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let recorded = Arc::new(Mutex::new(RecordedInputs::default()));
        let rec = recorded.clone();
        let cfg = Arc::new(cfg);

        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                let cfg = cfg.clone();
                let rec = rec.clone();
                tokio::spawn(async move {
                    // 1. Version
                    if s.write_all(RFB_VERSION_3_8).await.is_err() {
                        return;
                    }
                    let mut cver = [0u8; 12];
                    if s.read_exact(&mut cver).await.is_err() {
                        return;
                    }

                    // 2. Security
                    if let Some(pw) = &cfg.require_password {
                        // Offer Security Type 2 (VNC Auth).
                        if s.write_all(&[1, 2]).await.is_err() {
                            return;
                        }
                        let Ok(chosen) = s.read_u8().await else {
                            return;
                        };
                        if chosen != 2 {
                            return;
                        }
                        let challenge: [u8; 16] = [
                            0x10, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc,
                            0xdd, 0xee, 0xff, 0x01,
                        ];
                        if s.write_all(&challenge).await.is_err() {
                            return;
                        }
                        let mut resp = [0u8; 16];
                        if s.read_exact(&mut resp).await.is_err() {
                            return;
                        }
                        let expected = vnc_des_encrypt_challenge(pw.as_bytes(), &challenge);
                        if resp != expected {
                            let reason = b"wrong password";
                            let mut fail = Vec::new();
                            fail.extend_from_slice(&1u32.to_be_bytes());
                            fail.extend_from_slice(&(reason.len() as u32).to_be_bytes());
                            fail.extend_from_slice(reason);
                            let _ = s.write_all(&fail).await;
                            return;
                        }
                        if s.write_all(&0u32.to_be_bytes()).await.is_err() {
                            return;
                        }
                    } else {
                        // Offer Security Type 1 (None).
                        if s.write_all(&[1, 1]).await.is_err() {
                            return;
                        }
                        let Ok(chosen) = s.read_u8().await else {
                            return;
                        };
                        if chosen != 1 {
                            return;
                        }
                        if s.write_all(&0u32.to_be_bytes()).await.is_err() {
                            return;
                        }
                    }

                    // 3. ClientInit
                    let Ok(_shared) = s.read_u8().await else {
                        return;
                    };

                    // 4. ServerInit
                    let name = b"Tart-macOS";
                    let mut init = Vec::new();
                    init.extend_from_slice(&cfg.width.to_be_bytes());
                    init.extend_from_slice(&cfg.height.to_be_bytes());
                    init.extend_from_slice(&PixelFormat::bgra32_le().to_wire());
                    init.extend_from_slice(&(name.len() as u32).to_be_bytes());
                    init.extend_from_slice(name);
                    if s.write_all(&init).await.is_err() {
                        return;
                    }

                    let mut cur_w = cfg.width;
                    let mut cur_h = cfg.height;
                    let mut cur_pixels = cfg.bgra_pixels.clone();
                    let mut sent_resize = false;

                    // 5. Message loop
                    while let Ok(msg) = s.read_u8().await {
                        match msg {
                            MSG_SET_PIXEL_FORMAT => {
                                let mut buf = [0u8; 19];
                                if s.read_exact(&mut buf).await.is_err() {
                                    break;
                                }
                            }
                            MSG_SET_ENCODINGS => {
                                let Ok(_pad) = s.read_u8().await else {
                                    break;
                                };
                                let Ok(n) = s.read_u16().await else {
                                    break;
                                };
                                let mut buf = vec![0u8; usize::from(n) * 4];
                                if s.read_exact(&mut buf).await.is_err() {
                                    break;
                                }
                            }
                            MSG_FRAMEBUFFER_UPDATE_REQUEST => {
                                let mut req = [0u8; 9];
                                if s.read_exact(&mut req).await.is_err() {
                                    break;
                                }
                                if let Some((nw, nh, ref npix)) = cfg.resize_on_first_update
                                    && !sent_resize
                                {
                                    sent_resize = true;
                                    cur_w = nw;
                                    cur_h = nh;
                                    cur_pixels = npix.clone();
                                    let mut out = Vec::new();
                                    out.push(SRV_FRAMEBUFFER_UPDATE);
                                    out.push(0);
                                    out.extend_from_slice(&1u16.to_be_bytes());
                                    out.extend_from_slice(&0u16.to_be_bytes());
                                    out.extend_from_slice(&0u16.to_be_bytes());
                                    out.extend_from_slice(&nw.to_be_bytes());
                                    out.extend_from_slice(&nh.to_be_bytes());
                                    out.extend_from_slice(&ENCODING_DESKTOP_SIZE.to_be_bytes());
                                    if s.write_all(&out).await.is_err() {
                                        break;
                                    }
                                    continue;
                                }

                                // Emit a Bell before the update to ensure non-frame messages are drained.
                                if s.write_all(&[SRV_BELL]).await.is_err() {
                                    break;
                                }

                                if cfg.split_tiles && cur_h >= 2 {
                                    let top_h = cur_h / 2;
                                    let bot_h = cur_h - top_h;
                                    let split_at = usize::from(cur_w) * usize::from(top_h) * 4;
                                    let mut out = Vec::new();
                                    out.push(SRV_FRAMEBUFFER_UPDATE);
                                    out.push(0);
                                    out.extend_from_slice(&2u16.to_be_bytes());
                                    // Top tile
                                    out.extend_from_slice(&0u16.to_be_bytes());
                                    out.extend_from_slice(&0u16.to_be_bytes());
                                    out.extend_from_slice(&cur_w.to_be_bytes());
                                    out.extend_from_slice(&top_h.to_be_bytes());
                                    out.extend_from_slice(&ENCODING_RAW.to_be_bytes());
                                    out.extend_from_slice(&cur_pixels[..split_at]);
                                    // Bottom tile
                                    out.extend_from_slice(&0u16.to_be_bytes());
                                    out.extend_from_slice(&top_h.to_be_bytes());
                                    out.extend_from_slice(&cur_w.to_be_bytes());
                                    out.extend_from_slice(&bot_h.to_be_bytes());
                                    out.extend_from_slice(&ENCODING_RAW.to_be_bytes());
                                    out.extend_from_slice(&cur_pixels[split_at..]);
                                    if s.write_all(&out).await.is_err() {
                                        break;
                                    }
                                } else {
                                    let mut out = Vec::new();
                                    out.push(SRV_FRAMEBUFFER_UPDATE);
                                    out.push(0);
                                    out.extend_from_slice(&1u16.to_be_bytes());
                                    out.extend_from_slice(&0u16.to_be_bytes());
                                    out.extend_from_slice(&0u16.to_be_bytes());
                                    out.extend_from_slice(&cur_w.to_be_bytes());
                                    out.extend_from_slice(&cur_h.to_be_bytes());
                                    out.extend_from_slice(&ENCODING_RAW.to_be_bytes());
                                    out.extend_from_slice(&cur_pixels);
                                    if s.write_all(&out).await.is_err() {
                                        break;
                                    }
                                }
                            }
                            MSG_KEY_EVENT => {
                                let mut buf = [0u8; 7];
                                if s.read_exact(&mut buf).await.is_err() {
                                    break;
                                }
                                let down = buf[0] != 0;
                                let ks = u32::from_be_bytes([buf[3], buf[4], buf[5], buf[6]]);
                                rec.lock().unwrap().key_events.push((down, ks));
                            }
                            MSG_POINTER_EVENT => {
                                let mut buf = [0u8; 5];
                                if s.read_exact(&mut buf).await.is_err() {
                                    break;
                                }
                                let mask = buf[0];
                                let x = u16::from_be_bytes([buf[1], buf[2]]);
                                let y = u16::from_be_bytes([buf[3], buf[4]]);
                                rec.lock().unwrap().pointer_events.push((mask, x, y));
                            }
                            _ => break,
                        }
                    }
                });
            }
        });
        (addr, recorded)
    }

    #[tokio::test]
    async fn refuses_non_loopback_addresses() {
        let err = RfbClient::connect_loopback(
            "10.0.0.5:5900".parse().unwrap(),
            None,
            Duration::from_secs(1),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, RfbError::NonLoopback(_)));
    }

    #[tokio::test]
    async fn handshake_none_and_tiled_screenshot_capture_produce_exact_png() {
        // 2x2 BGRA32 LE:
        // (0,0) = RGB(255, 0, 0),   (1,0) = RGB(0, 255, 0)
        // (0,1) = RGB(0, 0, 255),   (1,1) = RGB(18, 52, 86)
        let bgra = vec![
            0, 0, 255, 255, 0, 255, 0, 255, // row 0
            255, 0, 0, 255, 86, 52, 18, 255, // row 1
        ];
        let (addr, _) = spawn_mock_rfb(MockRfbConfig {
            require_password: None,
            width: 2,
            height: 2,
            bgra_pixels: bgra,
            split_tiles: true,
            resize_on_first_update: None,
        })
        .await;

        let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(3))
            .await
            .unwrap();
        assert_eq!(client.framebuffer_dimensions(), (2, 2));
        assert_eq!(client.desktop_name(), "Tart-macOS");

        let png = client.capture_png().await.unwrap();
        let expected_rgb = vec![
            255, 0, 0, 0, 255, 0, // row 0
            0, 0, 255, 18, 52, 86, // row 1
        ];
        assert_eq!(png_dimensions(&png), Some((2, 2)));
        assert_eq!(
            png,
            lab_core::png::encode_rgb8_png(2, 2, &expected_rgb).unwrap()
        );
        let frame = client.capture_rgb_frame().await.unwrap();
        assert_eq!((frame.width, frame.height), (2, 2));
        assert_eq!(frame.rgb, expected_rgb);
    }

    #[tokio::test]
    async fn handshake_vnc_des_auth_accepts_valid_and_rejects_wrong_password() {
        let bgra = vec![0xaa, 0xbb, 0xcc, 0xff]; // 1x1 RGB(0xcc, 0xbb, 0xaa)
        let (addr, _) = spawn_mock_rfb(MockRfbConfig {
            require_password: Some("tart-pass-123".into()),
            width: 1,
            height: 1,
            bgra_pixels: bgra,
            split_tiles: false,
            resize_on_first_update: None,
        })
        .await;

        // Wrong password fails cleanly with AuthFailed.
        let bad = RfbClient::connect_loopback(addr, Some("wrongpw"), Duration::from_secs(3))
            .await
            .unwrap_err();
        assert!(matches!(bad, RfbError::AuthFailed(_)), "got {bad:?}");

        // Valid password connects and captures exact pixel.
        let mut client =
            RfbClient::connect_loopback(addr, Some("tart-pass-123"), Duration::from_secs(3))
                .await
                .unwrap();
        let frame = client.capture_rgb_frame().await.unwrap();
        assert_eq!((frame.width, frame.height), (1, 1));
        assert_eq!(frame.rgb, vec![0xcc, 0xbb, 0xaa]);
    }

    #[tokio::test]
    async fn handles_desktop_size_pseudo_encoding_during_capture() {
        let initial = vec![0u8; 4];
        let resized = vec![
            10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, // 3x1
        ];
        let (addr, _) = spawn_mock_rfb(MockRfbConfig {
            require_password: None,
            width: 1,
            height: 1,
            bgra_pixels: initial,
            split_tiles: false,
            resize_on_first_update: Some((3, 1, resized)),
        })
        .await;

        let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(3))
            .await
            .unwrap();
        let frame = client.capture_rgb_frame().await.unwrap();
        assert_eq!((frame.width, frame.height), (3, 1));
        assert_eq!(client.framebuffer_dimensions(), (3, 1));
        assert_eq!(frame.rgb, vec![30, 20, 10, 60, 50, 40, 90, 80, 70]);
    }

    #[tokio::test]
    async fn sends_mouse_events_drag_scroll_and_clamps_to_framebuffer() {
        let (addr, recorded) = spawn_mock_rfb(MockRfbConfig {
            require_password: None,
            width: 1000,
            height: 500,
            bgra_pixels: vec![0u8; 1000 * 500 * 4],
            split_tiles: false,
            resize_on_first_update: None,
        })
        .await;

        let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(3))
            .await
            .unwrap();

        // Low-level tablet-space MouseInputEvent roundtrip + persistent button state.
        let tx = scale_to_tablet(250, 1000).unwrap();
        let ty = scale_to_tablet(125, 500).unwrap();
        client
            .send_mouse_events(&[
                MouseInputEvent::AbsMove { x: tx, y: ty },
                MouseInputEvent::Button {
                    button: MouseButton::Left,
                    down: true,
                },
                MouseInputEvent::Button {
                    button: MouseButton::Left,
                    down: false,
                },
            ])
            .await
            .unwrap();

        // High-level drag (clamped target past bounds) + horizontal/vertical scroll.
        client
            .send_mouse_action(&RfbMouseAction::Drag {
                from_x: 10,
                from_y: 20,
                to_x: 5000,
                to_y: 5000,
                button: RfbMouseButton::Left,
                steps: 2,
                dwell: Duration::ZERO,
                step_delay: Duration::ZERO,
                release_dwell: Duration::ZERO,
            })
            .await
            .unwrap();
        client
            .send_mouse_action(&RfbMouseAction::Scroll {
                x: 100,
                y: 200,
                delta_y: -1,
                delta_x: 1,
                step_delay: Duration::ZERO,
            })
            .await
            .unwrap();

        drop(client);
        tokio::time::sleep(Duration::from_millis(30)).await;

        let evs = recorded.lock().unwrap().pointer_events.clone();
        assert_eq!(evs[0], (0, 250, 125));
        assert_eq!(evs[1], (button_mask::LEFT, 250, 125));
        assert_eq!(evs[2], (0, 250, 125));
        // Drag: move to (10,20), press at (10,20), midpoint, clamped end (999,499), release.
        assert_eq!(evs[3], (0, 10, 20));
        assert_eq!(evs[4], (button_mask::LEFT, 10, 20));
        assert_eq!(evs[5], (button_mask::LEFT, 504, 259));
        assert_eq!(evs[6], (button_mask::LEFT, 999, 499));
        assert_eq!(evs[7], (0, 999, 499));
        // Scroll: move to (100,200), wheel-down press/release, wheel-right press/release.
        assert_eq!(evs[8], (0, 100, 200));
        assert_eq!(evs[9], (button_mask::WHEEL_DOWN, 100, 200));
        assert_eq!(evs[10], (0, 100, 200));
        assert_eq!(evs[11], (button_mask::WHEEL_RIGHT, 100, 200));
        assert_eq!(evs[12], (0, 100, 200));
    }

    #[tokio::test]
    async fn sends_key_chords_in_order_and_raii_drop_releases_held_modifiers() {
        let (addr, recorded) = spawn_mock_rfb(MockRfbConfig {
            require_password: None,
            width: 100,
            height: 100,
            bgra_pixels: vec![0u8; 100 * 100 * 4],
            split_tiles: false,
            resize_on_first_update: None,
        })
        .await;

        let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(3))
            .await
            .unwrap();

        // Send Shift + A -> Shift_L down, 'A' down, 'A' up, Shift_L up.
        client
            .send_key_chord(&[code::LEFTSHIFT, code::A], Duration::ZERO)
            .await
            .unwrap();
        assert!(client.held_keysyms().is_empty());

        // Hold Ctrl + Alt + mouse Left and drop client WITHOUT releasing -> Drop RAII must flush releases!
        client.send_key_event(x11::CONTROL_L, true).await.unwrap();
        client.send_key_event(x11::ALT_L, true).await.unwrap();
        client
            .send_pointer_event(button_mask::LEFT, 42, 43)
            .await
            .unwrap();
        assert_eq!(client.held_keysyms(), &[x11::CONTROL_L, x11::ALT_L]);
        drop(client);

        tokio::time::sleep(Duration::from_millis(40)).await;

        let rec = recorded.lock().unwrap();
        assert_eq!(
            rec.key_events,
            vec![
                (true, x11::SHIFT_L),
                (true, u32::from(b'A')),
                (false, u32::from(b'A')),
                (false, x11::SHIFT_L),
                // Held explicitly before Drop:
                (true, x11::CONTROL_L),
                (true, x11::ALT_L),
                // Automatically released in reverse order by Drop RAII!
                (false, x11::ALT_L),
                (false, x11::CONTROL_L),
            ]
        );
        assert_eq!(
            rec.pointer_events,
            vec![(button_mask::LEFT, 42, 43), (0, 42, 43)]
        );
    }

    #[test]
    fn tablet_to_pixel_roundtrips_every_pixel_on_1440_wide_display() {
        for x in 0..1440u32 {
            let t = scale_to_tablet(x, 1440).unwrap();
            assert_eq!(u32::from(tablet_to_pixel(t, 1440)), x);
        }
        assert_eq!(tablet_to_pixel(u32::MAX, 1440), 1439);
        assert_eq!(tablet_to_pixel(0, 1), 0);
        assert_eq!(tablet_to_pixel(100, 0), 0);
    }

    #[tokio::test]
    async fn send_key_chord_steps_and_mouse_steps_support_split_keys_and_hscroll() {
        let (addr, recorded) = spawn_mock_rfb(MockRfbConfig {
            require_password: None,
            width: 200,
            height: 100,
            bgra_pixels: vec![0u8; 200 * 100 * 4],
            split_tiles: false,
            resize_on_first_update: None,
        })
        .await;

        let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(5))
            .await
            .unwrap();

        client
            .send_key_chord_steps(
                &[
                    KeyChordStep {
                        keycodes: vec![code::LEFTCTRL],
                        action: KeyAction::Down,
                        delay_ms: Some(1),
                    },
                    KeyChordStep::press(vec![code::C]),
                    KeyChordStep {
                        keycodes: vec![code::LEFTCTRL],
                        action: KeyAction::Up,
                        delay_ms: None,
                    },
                    KeyChordStep {
                        keycodes: vec![code::SPACE],
                        action: KeyAction::Hold { hold_ms: 5 },
                        delay_ms: None,
                    },
                ],
                Duration::ZERO,
                Duration::ZERO,
            )
            .await
            .unwrap();
        assert!(client.held_keysyms().is_empty());

        let tx = scale_to_tablet(100, 200).unwrap();
        let ty = scale_to_tablet(50, 100).unwrap();
        client
            .send_mouse_steps(&[
                MouseStep::new(vec![MouseInputEvent::AbsMove { x: tx, y: ty }], Some(1)),
                MouseStep::new(
                    vec![
                        MouseInputEvent::Button {
                            button: MouseButton::WheelLeft,
                            down: true,
                        },
                        MouseInputEvent::Button {
                            button: MouseButton::WheelLeft,
                            down: false,
                        },
                    ],
                    None,
                ),
                MouseStep::new(
                    vec![
                        MouseInputEvent::Button {
                            button: MouseButton::WheelRight,
                            down: true,
                        },
                        MouseInputEvent::Button {
                            button: MouseButton::WheelRight,
                            down: false,
                        },
                    ],
                    None,
                ),
            ])
            .await
            .unwrap();
        drop(client);
        tokio::time::sleep(Duration::from_millis(30)).await;

        let rec = recorded.lock().unwrap();
        assert_eq!(
            rec.key_events,
            vec![
                (true, x11::CONTROL_L),
                (true, u32::from(b'c')),
                (false, u32::from(b'c')),
                (false, x11::CONTROL_L),
                (true, u32::from(b' ')),
                (false, u32::from(b' ')),
            ]
        );
        assert_eq!(
            rec.pointer_events,
            vec![
                (0, 100, 50),
                (button_mask::WHEEL_LEFT, 100, 50),
                (0, 100, 50),
                (button_mask::WHEEL_RIGHT, 100, 50),
                (0, 100, 50),
            ]
        );
    }
}
