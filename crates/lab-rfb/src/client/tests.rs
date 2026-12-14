use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lab_core::keymap::code;
use lab_core::mouse::{png_dimensions, scale_to_tablet};
use lab_core::{KeyAction, KeyChordStep, MouseButton, MouseInputEvent, MouseStep};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::auth::vnc_des_encrypt_challenge;
use crate::frame::PixelFormat;
use crate::keysym::x11;
use crate::{RFB_VERSION_3_8, RfbError, RfbMouseAction, RfbMouseButton, button_mask};

struct MockRfbConfig {
    require_password: Option<String>,
    width: u16,
    height: u16,
    bgra_pixels: Vec<u8>,
    split_tiles: bool,
    resize_on_first_update: Option<(u16, u16, Vec<u8>)>,
}

impl MockRfbConfig {
    fn blank(width: u16, height: u16) -> Self {
        Self {
            require_password: None,
            width,
            height,
            bgra_pixels: vec![0u8; usize::from(width) * usize::from(height) * 4],
            split_tiles: false,
            resize_on_first_update: None,
        }
    }
}

#[derive(Debug, Default)]
struct RecordedInputs {
    key_events: Vec<(bool, u32)>,
    pointer_events: Vec<(u8, u16, u16)>,
}

fn push_fbu_header(out: &mut Vec<u8>, num_rects: u16) {
    out.extend_from_slice(&[SRV_FRAMEBUFFER_UPDATE, 0]);
    out.extend_from_slice(&num_rects.to_be_bytes());
}

fn push_fbu_rect(out: &mut Vec<u8>, x: u16, y: u16, w: u16, h: u16, encoding: i32) {
    out.extend_from_slice(&x.to_be_bytes());
    out.extend_from_slice(&y.to_be_bytes());
    out.extend_from_slice(&w.to_be_bytes());
    out.extend_from_slice(&h.to_be_bytes());
    out.extend_from_slice(&encoding.to_be_bytes());
}

async fn write_server_init(s: &mut TcpStream, w: u16, h: u16, name: &[u8]) -> std::io::Result<()> {
    let mut init = Vec::new();
    init.extend_from_slice(&w.to_be_bytes());
    init.extend_from_slice(&h.to_be_bytes());
    init.extend_from_slice(&PixelFormat::bgra32_le().to_wire());
    init.extend_from_slice(&(name.len() as u32).to_be_bytes());
    init.extend_from_slice(name);
    s.write_all(&init).await
}

async fn rfb_handshake_none(s: &mut TcpStream, w: u16, h: u16, name: &[u8]) -> bool {
    let mut cver = [0u8; 12];
    s.write_all(RFB_VERSION_3_8).await.is_ok()
        && s.read_exact(&mut cver).await.is_ok()
        && s.write_all(&[1, 1]).await.is_ok()
        && s.read_u8().await.ok() == Some(1)
        && s.write_all(&0u32.to_be_bytes()).await.is_ok()
        && s.read_u8().await.is_ok()
        && write_server_init(s, w, h, name).await.is_ok()
}

/// Drain client messages until a `FramebufferUpdateRequest` arrives; returns `false` on EOF/error.
async fn read_until_fbu_request(s: &mut TcpStream) -> bool {
    while let Ok(msg) = s.read_u8().await {
        match msg {
            MSG_SET_PIXEL_FORMAT => {
                if s.read_exact(&mut [0u8; 19]).await.is_err() {
                    return false;
                }
            }
            MSG_SET_ENCODINGS => {
                let Ok(_) = s.read_u8().await else {
                    return false;
                };
                let Ok(n) = s.read_u16().await else {
                    return false;
                };
                let mut b = vec![0u8; usize::from(n) * 4];
                if s.read_exact(&mut b).await.is_err() {
                    return false;
                }
            }
            MSG_POINTER_EVENT => {
                if s.read_exact(&mut [0u8; 5]).await.is_err() {
                    return false;
                }
            }
            MSG_FRAMEBUFFER_UPDATE_REQUEST => {
                return s.read_exact(&mut [0u8; 9]).await.is_ok();
            }
            _ => return false,
        }
    }
    false
}

async fn spawn_custom_rfb<F, Fut>(
    w: u16,
    h: u16,
    name: &'static [u8],
    on_ready: F,
) -> (SocketAddr, tokio::task::JoinHandle<()>)
where
    F: FnOnce(TcpStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut s, _) = listener.accept().await.unwrap();
        assert!(rfb_handshake_none(&mut s, w, h, name).await);
        on_ready(s).await;
    });
    (addr, handle)
}

async fn spawn_mock_rfb(cfg: MockRfbConfig) -> (SocketAddr, Arc<Mutex<RecordedInputs>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let recorded = Arc::new(Mutex::new(RecordedInputs::default()));
    let rec = recorded.clone();
    let cfg = Arc::new(cfg);

    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let (cfg, rec) = (cfg.clone(), rec.clone());
            tokio::spawn(async move {
                if let Some(pw) = &cfg.require_password {
                    let mut cver = [0u8; 12];
                    if s.write_all(RFB_VERSION_3_8).await.is_err()
                        || s.read_exact(&mut cver).await.is_err()
                        || s.write_all(&[1, 2]).await.is_err()
                        || s.read_u8().await.ok() != Some(2)
                    {
                        return;
                    }
                    let challenge: [u8; 16] = [
                        0x10, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc,
                        0xdd, 0xee, 0xff, 0x01,
                    ];
                    let mut resp = [0u8; 16];
                    if s.write_all(&challenge).await.is_err()
                        || s.read_exact(&mut resp).await.is_err()
                    {
                        return;
                    }
                    if resp != vnc_des_encrypt_challenge(pw.as_bytes(), &challenge) {
                        let reason = b"wrong password";
                        let mut fail = Vec::new();
                        fail.extend_from_slice(&1u32.to_be_bytes());
                        fail.extend_from_slice(&(reason.len() as u32).to_be_bytes());
                        fail.extend_from_slice(reason);
                        let _ = s.write_all(&fail).await;
                        return;
                    }
                    if s.write_all(&0u32.to_be_bytes()).await.is_err()
                        || s.read_u8().await.is_err()
                        || write_server_init(&mut s, cfg.width, cfg.height, b"Tart-macOS")
                            .await
                            .is_err()
                    {
                        return;
                    }
                } else if !rfb_handshake_none(&mut s, cfg.width, cfg.height, b"Tart-macOS").await {
                    return;
                }

                let (mut cur_w, mut cur_h, mut cur_pixels) =
                    (cfg.width, cfg.height, cfg.bgra_pixels.clone());
                let mut sent_resize = false;

                while let Ok(msg) = s.read_u8().await {
                    match msg {
                        MSG_SET_PIXEL_FORMAT => {
                            if s.read_exact(&mut [0u8; 19]).await.is_err() {
                                break;
                            }
                        }
                        MSG_SET_ENCODINGS => {
                            let Ok(_) = s.read_u8().await else { break };
                            let Ok(n) = s.read_u16().await else { break };
                            if s.read_exact(&mut vec![0u8; usize::from(n) * 4])
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        MSG_FRAMEBUFFER_UPDATE_REQUEST => {
                            if s.read_exact(&mut [0u8; 9]).await.is_err() {
                                break;
                            }
                            if let Some((nw, nh, ref npix)) = cfg.resize_on_first_update
                                && !sent_resize
                            {
                                sent_resize = true;
                                (cur_w, cur_h, cur_pixels) = (nw, nh, npix.clone());
                                let mut out = Vec::new();
                                push_fbu_header(&mut out, 1);
                                push_fbu_rect(&mut out, 0, 0, nw, nh, ENCODING_DESKTOP_SIZE);
                                if s.write_all(&out).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            if s.write_all(&[SRV_BELL]).await.is_err() {
                                break;
                            }
                            let mut out = Vec::new();
                            if cfg.split_tiles && cur_h >= 2 {
                                let (top_h, bot_h) = (cur_h / 2, cur_h - cur_h / 2);
                                let split_at = usize::from(cur_w) * usize::from(top_h) * 4;
                                push_fbu_header(&mut out, 2);
                                push_fbu_rect(&mut out, 0, 0, cur_w, top_h, ENCODING_RAW);
                                out.extend_from_slice(&cur_pixels[..split_at]);
                                push_fbu_rect(&mut out, 0, top_h, cur_w, bot_h, ENCODING_RAW);
                                out.extend_from_slice(&cur_pixels[split_at..]);
                            } else {
                                push_fbu_header(&mut out, 1);
                                push_fbu_rect(&mut out, 0, 0, cur_w, cur_h, ENCODING_RAW);
                                out.extend_from_slice(&cur_pixels);
                            }
                            if s.write_all(&out).await.is_err() {
                                break;
                            }
                        }
                        MSG_KEY_EVENT => {
                            let mut buf = [0u8; 7];
                            if s.read_exact(&mut buf).await.is_err() {
                                break;
                            }
                            let ks = u32::from_be_bytes([buf[3], buf[4], buf[5], buf[6]]);
                            rec.lock().unwrap().key_events.push((buf[0] != 0, ks));
                        }
                        MSG_POINTER_EVENT => {
                            let mut buf = [0u8; 5];
                            if s.read_exact(&mut buf).await.is_err() {
                                break;
                            }
                            let x = u16::from_be_bytes([buf[1], buf[2]]);
                            let y = u16::from_be_bytes([buf[3], buf[4]]);
                            rec.lock().unwrap().pointer_events.push((buf[0], x, y));
                        }
                        _ => break,
                    }
                }
            });
        }
    });
    (addr, recorded)
}

async fn connect_blank(w: u16, h: u16) -> (RfbClient, Arc<Mutex<RecordedInputs>>) {
    let (addr, recorded) = spawn_mock_rfb(MockRfbConfig::blank(w, h)).await;
    let client = RfbClient::connect_loopback(addr, None, Duration::from_secs(5))
        .await
        .unwrap();
    (client, recorded)
}

fn key_step(keycodes: &[u32], action: KeyAction, delay_ms: Option<u32>) -> KeyChordStep {
    KeyChordStep {
        keycodes: keycodes.to_vec(),
        action,
        delay_ms,
    }
}

fn btn_click(button: MouseButton) -> MouseStep {
    MouseStep::new(
        vec![
            MouseInputEvent::Button { button, down: true },
            MouseInputEvent::Button {
                button,
                down: false,
            },
        ],
        None,
    )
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
    let bgra = vec![
        0, 0, 255, 255, 0, 255, 0, 255, // row 0
        255, 0, 0, 255, 86, 52, 18, 255, // row 1
    ];
    let (addr, _) = spawn_mock_rfb(MockRfbConfig {
        split_tiles: true,
        bgra_pixels: bgra,
        ..MockRfbConfig::blank(2, 2)
    })
    .await;

    let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(client.framebuffer_dimensions(), (2, 2));
    assert_eq!(client.desktop_name(), "Tart-macOS");

    let png = client.capture_png().await.unwrap();
    let expected_rgb = vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 18, 52, 86];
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
    let (addr, _) = spawn_mock_rfb(MockRfbConfig {
        require_password: Some("tart-pass-123".into()),
        bgra_pixels: vec![0xaa, 0xbb, 0xcc, 0xff],
        ..MockRfbConfig::blank(1, 1)
    })
    .await;

    let bad = RfbClient::connect_loopback(addr, Some("wrongpw"), Duration::from_secs(3))
        .await
        .unwrap_err();
    assert!(matches!(bad, RfbError::AuthFailed(_)), "got {bad:?}");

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
    let resized = vec![10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255];
    let (addr, _) = spawn_mock_rfb(MockRfbConfig {
        resize_on_first_update: Some((3, 1, resized)),
        ..MockRfbConfig::blank(1, 1)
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
    let (mut client, recorded) = connect_blank(1000, 500).await;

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

    assert_eq!(
        recorded.lock().unwrap().pointer_events,
        vec![
            (0, 250, 125),
            (button_mask::LEFT, 250, 125),
            (0, 250, 125),
            (0, 10, 20),
            (button_mask::LEFT, 10, 20),
            (button_mask::LEFT, 504, 259),
            (button_mask::LEFT, 999, 499),
            (0, 999, 499),
            (0, 100, 200),
            (button_mask::WHEEL_DOWN, 100, 200),
            (0, 100, 200),
            (button_mask::WHEEL_RIGHT, 100, 200),
            (0, 100, 200),
        ]
    );
}

#[tokio::test]
async fn sends_key_chords_in_order_and_raii_drop_releases_held_modifiers() {
    let (mut client, recorded) = connect_blank(100, 100).await;

    client
        .send_key_chord(&[code::LEFTSHIFT, code::A], Duration::ZERO)
        .await
        .unwrap();
    assert!(client.held_keysyms().is_empty());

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
            (true, x11::CONTROL_L),
            (true, x11::ALT_L),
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
    let (mut client, recorded) = connect_blank(200, 100).await;

    client
        .send_key_chord_steps(
            &[
                key_step(&[code::LEFTCTRL], KeyAction::Down, Some(1)),
                KeyChordStep::press(vec![code::C]),
                key_step(&[code::LEFTCTRL], KeyAction::Up, None),
                key_step(&[code::SPACE], KeyAction::Hold { hold_ms: 5 }, None),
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
            btn_click(MouseButton::WheelLeft),
            btn_click(MouseButton::WheelRight),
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
    let (addr, server) = spawn_custom_rfb(2, 2, b"tiny", |mut s| async move {
        if read_until_fbu_request(&mut s).await {
            let mut out = Vec::new();
            push_fbu_header(&mut out, 1);
            push_fbu_rect(&mut out, 0, 0, u16::MAX, u16::MAX, ENCODING_RAW);
            let _ = s.write_all(&out).await;
        }
    })
    .await;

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
    let (mut client, recorded) = connect_blank(100, 100).await;

    for steps in [
        vec![
            key_step(&[code::LEFTSHIFT], KeyAction::Down, None),
            KeyChordStep::press(vec![code::A]),
            KeyChordStep::press(vec![code::KEY_1]),
            key_step(&[code::LEFTSHIFT], KeyAction::Up, None),
        ],
        vec![
            key_step(&[code::LEFTSHIFT, code::A], KeyAction::Down, None),
            key_step(&[code::A], KeyAction::Up, None),
            key_step(&[code::LEFTSHIFT], KeyAction::Up, None),
        ],
        vec![
            key_step(&[code::LEFTSHIFT, code::B], KeyAction::Down, None),
            key_step(&[code::LEFTSHIFT], KeyAction::Up, None),
            key_step(&[code::B], KeyAction::Up, None),
        ],
    ] {
        client
            .send_key_chord_steps(&steps, Duration::ZERO, Duration::ZERO)
            .await
            .unwrap();
        assert!(client.held_keysyms().is_empty());
    }

    drop(client);
    tokio::time::sleep(Duration::from_millis(30)).await;

    assert_eq!(
        recorded.lock().unwrap().key_events,
        vec![
            (true, x11::SHIFT_L),
            (true, u32::from(b'A')),
            (false, u32::from(b'A')),
            (true, u32::from(b'!')),
            (false, u32::from(b'!')),
            (false, x11::SHIFT_L),
            (true, x11::SHIFT_L),
            (true, u32::from(b'A')),
            (false, u32::from(b'A')),
            (false, x11::SHIFT_L),
            (true, x11::SHIFT_L),
            (true, u32::from(b'B')),
            (false, x11::SHIFT_L),
            (false, u32::from(b'B')),
        ]
    );
}

#[tokio::test]
async fn mid_frame_protocol_error_poisons_stream_and_evicts_via_is_transport_error() {
    let (addr, server) = spawn_custom_rfb(4, 4, b"test", |mut s| async move {
        if read_until_fbu_request(&mut s).await {
            let mut out = Vec::new();
            push_fbu_header(&mut out, 1);
            push_fbu_rect(&mut out, 0, 0, 4, 4, 7); // unrequested Tight encoding
            out.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
            let _ = s.write_all(&out).await;
            let _ = s.read(&mut [0u8; 16]).await;
        }
    })
    .await;

    let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(3))
        .await
        .unwrap();
    let err = client.capture_rgb_frame().await.unwrap_err();
    assert!(matches!(err, RfbError::Protocol(_)), "{err:?}");
    assert!(err.is_transport_error());
    assert!(client.is_poisoned());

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
    let (w, h): (u16, u16) = (64, 32);
    let mut bgra = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
    let mut expected_rgb = Vec::with_capacity(usize::from(w) * usize::from(h) * 3);
    for y in 0..h {
        for x in 0..w {
            let (r, g, b) = ((x * 4) as u8, (y * 8) as u8, ((x + y) * 2) as u8);
            bgra.extend_from_slice(&[b, g, r, 0xff]);
            expected_rgb.extend_from_slice(&[r, g, b]);
        }
    }
    let (addr, _) = spawn_mock_rfb(MockRfbConfig {
        bgra_pixels: bgra,
        ..MockRfbConfig::blank(w, h)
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
    let (mut client, _) = connect_blank(200, 200).await;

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
    let fbu_requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fbu_srv = fbu_requests.clone();

    let (addr, server) = spawn_custom_rfb(1000, 800, b"shrink", |mut s| async move {
        while read_until_fbu_request(&mut s).await {
            fbu_srv.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut out = Vec::new();
            push_fbu_header(&mut out, 2);
            push_fbu_rect(&mut out, 0, 0, 2, 2, ENCODING_DESKTOP_SIZE);
            push_fbu_rect(&mut out, 0, 0, 2, 2, ENCODING_RAW);
            out.extend_from_slice(&[1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]);
            if s.write_all(&out).await.is_err() {
                break;
            }
        }
    })
    .await;

    let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(3))
        .await
        .unwrap();
    client.send_pointer_event(0, 900, 700).await.unwrap();
    assert_eq!(
        (client.pointer_state().x, client.pointer_state().y),
        (900, 700)
    );

    let frame = client.capture_rgb_frame().await.unwrap();
    assert_eq!((frame.width, frame.height), (2, 2));
    assert_eq!(frame.rgb, vec![3, 2, 1, 6, 5, 4, 9, 8, 7, 12, 11, 10]);
    assert_eq!((client.pointer_state().x, client.pointer_state().y), (1, 1));
    assert_eq!(fbu_requests.load(std::sync::atomic::Ordering::Relaxed), 1);

    drop(client);
    server.await.unwrap();
}

#[tokio::test]
async fn prevalidates_chord_steps_and_preserves_already_held_modifiers() {
    let (mut client, recorded) = connect_blank(100, 100).await;

    let err = client
        .send_key_chord_steps(
            &[
                key_step(&[code::LEFTCTRL], KeyAction::Down, None),
                KeyChordStep::press(vec![99_999]),
            ],
            Duration::ZERO,
            Duration::ZERO,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, RfbError::InvalidInput(_)), "{err:?}");
    assert!(client.held_keysyms().is_empty());

    client
        .send_key_chord_steps(
            &[
                key_step(&[code::LEFTSHIFT], KeyAction::Down, None),
                KeyChordStep::press(vec![code::LEFTSHIFT, code::A]),
            ],
            Duration::ZERO,
            Duration::ZERO,
        )
        .await
        .unwrap();
    assert_eq!(client.held_keysyms(), &[x11::SHIFT_L]);

    client
        .send_pointer_event(button_mask::LEFT, 10, 10)
        .await
        .unwrap();
    client.release_all_inputs().await.unwrap();
    assert!(client.held_keysyms().is_empty());
    assert_eq!(client.pointer_state().button_mask, 0);

    drop(client);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        !recorded
            .lock()
            .unwrap()
            .key_events
            .iter()
            .any(|&(_, ks)| ks == x11::CONTROL_L)
    );
}

#[tokio::test]
async fn send_key_chord_with_hold_stages_modifier_lead_and_trail() {
    let (mut client, recorded) = connect_blank(100, 100).await;

    client
        .send_key_chord(&[code::LEFTSHIFT, code::L], Duration::from_millis(10))
        .await
        .unwrap();
    assert!(client.held_keysyms().is_empty());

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
    assert_eq!(
        recorded.lock().unwrap().key_events,
        vec![
            (true, x11::SHIFT_L),
            (true, u32::from(b'L')),
            (false, u32::from(b'L')),
            (false, x11::SHIFT_L),
            (true, x11::SHIFT_L),
            (true, x11::SHIFT_L),
            (true, u32::from(b'L')),
            (false, u32::from(b'L')),
            (false, x11::SHIFT_L),
        ]
    );
}
