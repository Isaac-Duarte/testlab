use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lab_core::keymap::code;
use lab_core::mouse::{png_dimensions, scale_to_tablet};
use lab_core::{KeyAction, KeyChordStep, MouseButton, MouseInputEvent, MouseStep};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

use super::*;
use crate::auth::vnc_des_encrypt_challenge;
use crate::frame::PixelFormat;
use crate::keysym::x11;
use crate::{RFB_VERSION_3_8, RfbError, RfbMouseAction, RfbMouseButton, button_mask};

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

#[tokio::test]
async fn rejects_oversized_raw_rect_before_allocating() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(RFB_VERSION_3_8).await.unwrap();
        let mut cver = [0u8; 12];
        s.read_exact(&mut cver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        assert_eq!(s.read_u8().await.unwrap(), 1);
        s.write_all(&0u32.to_be_bytes()).await.unwrap();
        let _shared = s.read_u8().await.unwrap();

        // Advertise a tiny 2x2 framebuffer.
        let mut init = Vec::new();
        init.extend_from_slice(&2u16.to_be_bytes());
        init.extend_from_slice(&2u16.to_be_bytes());
        init.extend_from_slice(&PixelFormat::bgra32_le().to_wire());
        init.extend_from_slice(&4u32.to_be_bytes());
        init.extend_from_slice(b"tiny");
        s.write_all(&init).await.unwrap();

        while let Ok(msg) = s.read_u8().await {
            match msg {
                MSG_SET_PIXEL_FORMAT => {
                    let mut b = [0u8; 19];
                    if s.read_exact(&mut b).await.is_err() {
                        break;
                    }
                }
                MSG_SET_ENCODINGS => {
                    let _ = s.read_u8().await;
                    let Ok(n) = s.read_u16().await else {
                        break;
                    };
                    let mut b = vec![0u8; usize::from(n) * 4];
                    if s.read_exact(&mut b).await.is_err() {
                        break;
                    }
                }
                MSG_FRAMEBUFFER_UPDATE_REQUEST => {
                    let mut req = [0u8; 9];
                    if s.read_exact(&mut req).await.is_err() {
                        break;
                    }
                    // Malicious 65535x65535 Raw rect header (~17.2 GiB) with no payload.
                    let mut out = Vec::new();
                    out.push(SRV_FRAMEBUFFER_UPDATE);
                    out.push(0);
                    out.extend_from_slice(&1u16.to_be_bytes());
                    out.extend_from_slice(&0u16.to_be_bytes());
                    out.extend_from_slice(&0u16.to_be_bytes());
                    out.extend_from_slice(&u16::MAX.to_be_bytes());
                    out.extend_from_slice(&u16::MAX.to_be_bytes());
                    out.extend_from_slice(&ENCODING_RAW.to_be_bytes());
                    let _ = s.write_all(&out).await;
                    break;
                }
                _ => break,
            }
        }
    });

    let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(3))
        .await
        .unwrap();
    let err = tokio::time::timeout(Duration::from_secs(2), client.capture_rgb_frame())
        .await
        .expect("oversized Raw rect should fail immediately without reading/allocating")
        .unwrap_err();
    assert!(
        matches!(err, RfbError::Protocol(ref msg) if msg.contains("exceeds framebuffer")),
        "expected Protocol error, got {err:?}"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn split_key_steps_track_shift_state_and_release_matching_keysyms() {
    let (addr, recorded) = spawn_mock_rfb(MockRfbConfig {
        require_password: None,
        width: 100,
        height: 100,
        bgra_pixels: vec![0u8; 100 * 100 * 4],
        split_tiles: false,
        resize_on_first_update: None,
    })
    .await;

    let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(5))
        .await
        .unwrap();

    // 1. Down([LEFTSHIFT]) -> Press([A]) -> Press([KEY_1]) -> Up([LEFTSHIFT])
    //    must emit 'A' and '!' while Shift is held and leave zero stuck keys.
    client
        .send_key_chord_steps(
            &[
                KeyChordStep {
                    keycodes: vec![code::LEFTSHIFT],
                    action: KeyAction::Down,
                    delay_ms: None,
                },
                KeyChordStep::press(vec![code::A]),
                KeyChordStep::press(vec![code::KEY_1]),
                KeyChordStep {
                    keycodes: vec![code::LEFTSHIFT],
                    action: KeyAction::Up,
                    delay_ms: None,
                },
            ],
            Duration::ZERO,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert!(client.held_keysyms().is_empty());

    // 2. Down([LEFTSHIFT, A]) -> Up([A]) -> Up([LEFTSHIFT])
    //    must release 'A' (not 'a') and leave zero stuck keys.
    client
        .send_key_chord_steps(
            &[
                KeyChordStep {
                    keycodes: vec![code::LEFTSHIFT, code::A],
                    action: KeyAction::Down,
                    delay_ms: None,
                },
                KeyChordStep {
                    keycodes: vec![code::A],
                    action: KeyAction::Up,
                    delay_ms: None,
                },
                KeyChordStep {
                    keycodes: vec![code::LEFTSHIFT],
                    action: KeyAction::Up,
                    delay_ms: None,
                },
            ],
            Duration::ZERO,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert!(client.held_keysyms().is_empty());

    // 3. Down([LEFTSHIFT, B]) -> Up([LEFTSHIFT]) -> Up([B]) (Shift released before B!)
    //    must still release held 'B' instead of leaking it as stuck.
    client
        .send_key_chord_steps(
            &[
                KeyChordStep {
                    keycodes: vec![code::LEFTSHIFT, code::B],
                    action: KeyAction::Down,
                    delay_ms: None,
                },
                KeyChordStep {
                    keycodes: vec![code::LEFTSHIFT],
                    action: KeyAction::Up,
                    delay_ms: None,
                },
                KeyChordStep {
                    keycodes: vec![code::B],
                    action: KeyAction::Up,
                    delay_ms: None,
                },
            ],
            Duration::ZERO,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert!(client.held_keysyms().is_empty());

    drop(client);
    tokio::time::sleep(Duration::from_millis(30)).await;

    let rec = recorded.lock().unwrap();
    assert_eq!(
        rec.key_events,
        vec![
            // Sequence 1:
            (true, x11::SHIFT_L),
            (true, u32::from(b'A')),
            (false, u32::from(b'A')),
            (true, u32::from(b'!')),
            (false, u32::from(b'!')),
            (false, x11::SHIFT_L),
            // Sequence 2:
            (true, x11::SHIFT_L),
            (true, u32::from(b'A')),
            (false, u32::from(b'A')),
            (false, x11::SHIFT_L),
            // Sequence 3:
            (true, x11::SHIFT_L),
            (true, u32::from(b'B')),
            (false, x11::SHIFT_L),
            (false, u32::from(b'B')),
        ]
    );
}

#[tokio::test]
async fn mid_frame_protocol_error_poisons_stream_and_evicts_via_is_transport_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(RFB_VERSION_3_8).await.unwrap();
        let mut cver = [0u8; 12];
        s.read_exact(&mut cver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        assert_eq!(s.read_u8().await.unwrap(), 1);
        s.write_all(&0u32.to_be_bytes()).await.unwrap();
        let _shared = s.read_u8().await.unwrap();

        let mut init = Vec::new();
        init.extend_from_slice(&4u16.to_be_bytes());
        init.extend_from_slice(&4u16.to_be_bytes());
        init.extend_from_slice(&PixelFormat::bgra32_le().to_wire());
        init.extend_from_slice(&4u32.to_be_bytes());
        init.extend_from_slice(b"test");
        s.write_all(&init).await.unwrap();

        while let Ok(msg) = s.read_u8().await {
            match msg {
                MSG_SET_PIXEL_FORMAT => {
                    let mut b = [0u8; 19];
                    if s.read_exact(&mut b).await.is_err() {
                        break;
                    }
                }
                MSG_SET_ENCODINGS => {
                    let _ = s.read_u8().await;
                    let Ok(n) = s.read_u16().await else {
                        break;
                    };
                    let mut b = vec![0u8; usize::from(n) * 4];
                    if s.read_exact(&mut b).await.is_err() {
                        break;
                    }
                }
                MSG_FRAMEBUFFER_UPDATE_REQUEST => {
                    let mut req = [0u8; 9];
                    if s.read_exact(&mut req).await.is_err() {
                        break;
                    }
                    // Send an unrequested encoding (Tight = 7) followed by unread trailing garbage.
                    let mut out = Vec::new();
                    out.push(SRV_FRAMEBUFFER_UPDATE);
                    out.push(0);
                    out.extend_from_slice(&1u16.to_be_bytes());
                    out.extend_from_slice(&0u16.to_be_bytes());
                    out.extend_from_slice(&0u16.to_be_bytes());
                    out.extend_from_slice(&4u16.to_be_bytes());
                    out.extend_from_slice(&4u16.to_be_bytes());
                    out.extend_from_slice(&7i32.to_be_bytes());
                    out.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
                    let _ = s.write_all(&out).await;
                    // Keep connection open so a non-poisoned client would read garbage next.
                    let mut wait_eof = [0u8; 16];
                    let _ = s.read(&mut wait_eof).await;
                    break;
                }
                _ => break,
            }
        }
    });

    let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(3))
        .await
        .unwrap();
    let err = client.capture_rgb_frame().await.unwrap_err();
    assert!(matches!(err, RfbError::Protocol(_)), "{err:?}");
    assert!(
        err.is_transport_error(),
        "Protocol errors must signal session eviction"
    );
    assert!(client.is_poisoned());

    // Subsequent calls must fail fast with BrokenPipe instead of reading desynced garbage.
    let err2 = client.capture_rgb_frame().await.unwrap_err();
    assert!(
        matches!(err2, RfbError::Io(ref io) if io.kind() == std::io::ErrorKind::BrokenPipe),
        "expected BrokenPipe on poisoned client, got {err2:?}"
    );
    drop(client);
    server.await.unwrap();
}

#[tokio::test]
async fn row_streaming_raw_capture_preserves_multi_row_gradient_exactly() {
    let w: u16 = 64;
    let h: u16 = 32;
    let mut bgra = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
    let mut expected_rgb = Vec::with_capacity(usize::from(w) * usize::from(h) * 3);
    for y in 0..h {
        for x in 0..w {
            let r = (x * 4) as u8;
            let g = (y * 8) as u8;
            let b = ((x + y) * 2) as u8;
            bgra.extend_from_slice(&[b, g, r, 0xff]);
            expected_rgb.extend_from_slice(&[r, g, b]);
        }
    }
    let (addr, _) = spawn_mock_rfb(MockRfbConfig {
        require_password: None,
        width: w,
        height: h,
        bgra_pixels: bgra,
        split_tiles: false,
        resize_on_first_update: None,
    })
    .await;

    let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(3))
        .await
        .unwrap();
    let frame = client.capture_rgb_frame().await.unwrap();
    assert_eq!((frame.width, frame.height), (u32::from(w), u32::from(h)));
    assert_eq!(frame.rgb, expected_rgb);
}

#[tokio::test]
async fn rejects_uncapped_scroll_ticks_and_drag_steps_and_clears_held_button_on_click() {
    let (addr, _) = spawn_mock_rfb(MockRfbConfig {
        require_password: None,
        width: 200,
        height: 200,
        bgra_pixels: vec![0u8; 200 * 200 * 4],
        split_tiles: false,
        resize_on_first_update: None,
    })
    .await;

    let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(3))
        .await
        .unwrap();

    let scroll_err = client
        .send_mouse_action(&RfbMouseAction::Scroll {
            x: 10,
            y: 10,
            delta_y: i32::MIN,
            delta_x: 0,
            step_delay: Duration::ZERO,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(scroll_err, RfbError::InvalidInput(_)),
        "{scroll_err:?}"
    );

    let drag_err = client
        .send_mouse_action(&RfbMouseAction::Drag {
            from_x: 0,
            from_y: 0,
            to_x: 50,
            to_y: 50,
            button: RfbMouseButton::Left,
            steps: u32::MAX,
            dwell: Duration::ZERO,
            step_delay: Duration::ZERO,
            release_dwell: Duration::ZERO,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(drag_err, RfbError::InvalidInput(_)),
        "{drag_err:?}"
    );

    // Holding Left then clicking Left must cleanly release Left (button_mask == 0).
    client
        .send_mouse_action(&RfbMouseAction::ButtonDown {
            x: 50,
            y: 50,
            button: RfbMouseButton::Left,
        })
        .await
        .unwrap();
    assert_eq!(client.pointer_state().button_mask, button_mask::LEFT);
    client
        .send_mouse_action(&RfbMouseAction::Click {
            x: 50,
            y: 50,
            button: RfbMouseButton::Left,
            hold: Duration::ZERO,
        })
        .await
        .unwrap();
    assert_eq!(client.pointer_state().button_mask, 0);
}

#[tokio::test]
async fn desktop_size_shrink_clamps_pointer_and_accepts_same_update_raw_frame() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let fbu_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fbu_srv = fbu_requests.clone();

    let server = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        s.write_all(RFB_VERSION_3_8).await.unwrap();
        let mut cver = [0u8; 12];
        s.read_exact(&mut cver).await.unwrap();
        s.write_all(&[1, 1]).await.unwrap();
        assert_eq!(s.read_u8().await.unwrap(), 1);
        s.write_all(&0u32.to_be_bytes()).await.unwrap();
        let _shared = s.read_u8().await.unwrap();

        // Start at 1000x800.
        let mut init = Vec::new();
        init.extend_from_slice(&1000u16.to_be_bytes());
        init.extend_from_slice(&800u16.to_be_bytes());
        init.extend_from_slice(&PixelFormat::bgra32_le().to_wire());
        init.extend_from_slice(&6u32.to_be_bytes());
        init.extend_from_slice(b"shrink");
        s.write_all(&init).await.unwrap();

        while let Ok(msg) = s.read_u8().await {
            match msg {
                MSG_SET_PIXEL_FORMAT => {
                    let mut b = [0u8; 19];
                    if s.read_exact(&mut b).await.is_err() {
                        break;
                    }
                }
                MSG_SET_ENCODINGS => {
                    let _ = s.read_u8().await;
                    let Ok(n) = s.read_u16().await else {
                        break;
                    };
                    let mut b = vec![0u8; usize::from(n) * 4];
                    if s.read_exact(&mut b).await.is_err() {
                        break;
                    }
                }
                MSG_POINTER_EVENT => {
                    let mut b = [0u8; 5];
                    if s.read_exact(&mut b).await.is_err() {
                        break;
                    }
                }
                MSG_FRAMEBUFFER_UPDATE_REQUEST => {
                    let mut req = [0u8; 9];
                    if s.read_exact(&mut req).await.is_err() {
                        break;
                    }
                    fbu_srv.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    // Send DesktopSize(2x2) + full Raw(2x2) in ONE FramebufferUpdate!
                    let mut out = Vec::new();
                    out.push(SRV_FRAMEBUFFER_UPDATE);
                    out.push(0);
                    out.extend_from_slice(&2u16.to_be_bytes());
                    // Rect 1: DesktopSize 2x2
                    out.extend_from_slice(&0u16.to_be_bytes());
                    out.extend_from_slice(&0u16.to_be_bytes());
                    out.extend_from_slice(&2u16.to_be_bytes());
                    out.extend_from_slice(&2u16.to_be_bytes());
                    out.extend_from_slice(&ENCODING_DESKTOP_SIZE.to_be_bytes());
                    // Rect 2: Raw 2x2
                    out.extend_from_slice(&0u16.to_be_bytes());
                    out.extend_from_slice(&0u16.to_be_bytes());
                    out.extend_from_slice(&2u16.to_be_bytes());
                    out.extend_from_slice(&2u16.to_be_bytes());
                    out.extend_from_slice(&ENCODING_RAW.to_be_bytes());
                    out.extend_from_slice(&[
                        1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255,
                    ]);
                    if s.write_all(&out).await.is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
    });

    let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(3))
        .await
        .unwrap();
    // Move pointer to (900, 700) on the 1000x800 display.
    client.send_pointer_event(0, 900, 700).await.unwrap();
    assert_eq!(
        (client.pointer_state().x, client.pointer_state().y),
        (900, 700)
    );

    let frame = client.capture_rgb_frame().await.unwrap();
    assert_eq!((frame.width, frame.height), (2, 2));
    assert_eq!(frame.rgb, vec![3, 2, 1, 6, 5, 4, 9, 8, 7, 12, 11, 10]);
    // Pointer must be clamped to the shrunk 2x2 display (0..=1, 0..=1).
    assert_eq!((client.pointer_state().x, client.pointer_state().y), (1, 1));
    // Must complete in exactly 1 FramebufferUpdateRequest roundtrip (no redundant re-request).
    assert_eq!(fbu_requests.load(std::sync::atomic::Ordering::Relaxed), 1);

    drop(client);
    server.await.unwrap();
}

#[tokio::test]
async fn prevalidates_chord_steps_and_preserves_already_held_modifiers() {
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

    // Invalid keycode in step 2 must reject before step 1 sends any key down.
    let err = client
        .send_key_chord_steps(
            &[
                KeyChordStep {
                    keycodes: vec![code::LEFTCTRL],
                    action: KeyAction::Down,
                    delay_ms: None,
                },
                KeyChordStep::press(vec![99_999]),
            ],
            Duration::ZERO,
            Duration::ZERO,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, RfbError::InvalidInput(_)), "{err:?}");
    assert!(client.held_keysyms().is_empty());

    // Down(Shift) followed by Press(Shift+A) must preserve Shift in held_keysyms.
    client
        .send_key_chord_steps(
            &[
                KeyChordStep {
                    keycodes: vec![code::LEFTSHIFT],
                    action: KeyAction::Down,
                    delay_ms: None,
                },
                KeyChordStep::press(vec![code::LEFTSHIFT, code::A]),
            ],
            Duration::ZERO,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(client.held_keysyms(), &[x11::SHIFT_L]);

    // Batched release_all_inputs clears both held keys and held mouse button.
    client
        .send_pointer_event(button_mask::LEFT, 10, 10)
        .await
        .unwrap();
    client.release_all_inputs().await.unwrap();
    assert!(client.held_keysyms().is_empty());
    assert_eq!(client.pointer_state().button_mask, 0);

    drop(client);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let rec = recorded.lock().unwrap();
    assert!(!rec.key_events.iter().any(|&(_, ks)| ks == x11::CONTROL_L));
}

#[tokio::test]
async fn send_key_chord_with_hold_stages_modifier_lead_and_trail() {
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

    // Non-zero hold stages Shift_L down -> lead -> 'L' down -> hold -> 'L' up -> trail -> Shift_L up.
    client
        .send_key_chord(&[code::LEFTSHIFT, code::L], Duration::from_millis(10))
        .await
        .unwrap();
    assert!(client.held_keysyms().is_empty());

    // Pre-held Shift is preserved across a staged non-zero hold chord.
    client.send_key_event(x11::SHIFT_L, true).await.unwrap();
    client
        .send_key_chord(&[code::LEFTSHIFT, code::L], Duration::from_millis(5))
        .await
        .unwrap();
    assert_eq!(client.held_keysyms(), &[x11::SHIFT_L]);
    client.release_all_inputs().await.unwrap();
    assert!(client.held_keysyms().is_empty());

    drop(client);
    tokio::time::sleep(Duration::from_millis(30)).await;
    let rec = recorded.lock().unwrap();
    assert_eq!(
        rec.key_events,
        vec![
            (true, x11::SHIFT_L),
            (true, u32::from(b'L')),
            (false, u32::from(b'L')),
            (false, x11::SHIFT_L),
            // Pre-held Shift + staged Shift+L + final release_all_inputs:
            (true, x11::SHIFT_L),
            (true, x11::SHIFT_L),
            (true, u32::from(b'L')),
            (false, u32::from(b'L')),
            (false, x11::SHIFT_L),
        ]
    );
}
