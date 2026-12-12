//! Framebuffer diffing, perceptual `dHash` fingerprinting, and CUA visual-settle gating.
//!
//! Operates directly on packed 8-bit RGB frames ([`RgbFrame`]) captured over loopback RFB on worker
//! nodes so `labd` stays a pure controller (ADR-0007 / ADR-0009).

use std::time::{Duration, Instant};

use lab_core::{CropRegion, SettleOptions, SettleReport};

use crate::{RfbClient, RfbError, RgbFrame};

/// Default per-channel absolute RGB delta (`0..=255`) above which a pixel counts as changed.
///
/// Filters subtle subpixel/dither noise while catching real UI updates.
pub const DEFAULT_PIXEL_DELTA_THRESHOLD: u8 = 8;

/// Pixel-level diff summary between two [`RgbFrame`] captures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameDiff {
    /// Fraction of pixels (`0.0..=1.0`) whose RGB channels differed beyond `pixel_delta_threshold`.
    pub changed_ratio: f32,
    /// Total count of changed pixels.
    pub changed_pixels: u64,
    /// Tight bounding box of all changed pixels in framebuffer coordinates, if any pixel changed.
    pub changed_bbox: Option<CropRegion>,
}

/// Compare two [`RgbFrame`] captures and report changed pixel fraction, count, and bounding box.
///
/// Mismatched dimensions or malformed RGB buffer lengths are handled gracefully as 100% changed
/// (covering the full `after` framebuffer when non-empty).
pub fn diff_frames(before: &RgbFrame, after: &RgbFrame, pixel_delta_threshold: u8) -> FrameDiff {
    let before_total = u64::from(before.width).saturating_mul(u64::from(before.height));
    let after_total = u64::from(after.width).saturating_mul(u64::from(after.height));

    if before_total == 0 && after_total == 0 {
        return FrameDiff {
            changed_ratio: 0.0,
            changed_pixels: 0,
            changed_bbox: None,
        };
    }

    let expected_before = usize::try_from(before_total)
        .ok()
        .and_then(|n| n.checked_mul(3));
    let expected_after = usize::try_from(after_total)
        .ok()
        .and_then(|n| n.checked_mul(3));

    if before.width != after.width
        || before.height != after.height
        || expected_before != Some(before.rgb.len())
        || expected_after != Some(after.rgb.len())
    {
        let changed_bbox = if after.width > 0 && after.height > 0 {
            Some(CropRegion {
                x: 0,
                y: 0,
                w: after.width,
                h: after.height,
            })
        } else if before.width > 0 && before.height > 0 {
            Some(CropRegion {
                x: 0,
                y: 0,
                w: before.width,
                h: before.height,
            })
        } else {
            None
        };
        let changed_pixels = if after_total > 0 {
            after_total
        } else {
            before_total
        };
        return FrameDiff {
            changed_ratio: 1.0,
            changed_pixels,
            changed_bbox,
        };
    }

    let width = after.width;
    let height = after.height;
    let row_bytes = (width as usize) * 3;
    let mut changed_pixels = 0u64;
    let mut min_x = u32::MAX;
    let mut min_y = u32::MAX;
    let mut max_x = 0u32;
    let mut max_y = 0u32;

    for y in 0..height {
        let row_start = (y as usize) * row_bytes;
        let b_row = &before.rgb[row_start..row_start + row_bytes];
        let a_row = &after.rgb[row_start..row_start + row_bytes];
        let mut row_changed = false;

        for (x_idx, (bp, ap)) in b_row
            .as_chunks::<3>()
            .0
            .iter()
            .zip(a_row.as_chunks::<3>().0.iter())
            .enumerate()
        {
            if bp[0].abs_diff(ap[0]) > pixel_delta_threshold
                || bp[1].abs_diff(ap[1]) > pixel_delta_threshold
                || bp[2].abs_diff(ap[2]) > pixel_delta_threshold
            {
                let x = x_idx as u32;
                changed_pixels += 1;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                row_changed = true;
            }
        }

        if row_changed {
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
    }

    if changed_pixels == 0 {
        return FrameDiff {
            changed_ratio: 0.0,
            changed_pixels: 0,
            changed_bbox: None,
        };
    }

    let changed_ratio = ((changed_pixels as f64) / (after_total as f64)).clamp(0.0, 1.0) as f32;
    FrameDiff {
        changed_ratio,
        changed_pixels,
        changed_bbox: Some(CropRegion {
            x: min_x,
            y: min_y,
            w: max_x - min_x + 1,
            h: max_y - min_y + 1,
        }),
    }
}

/// Compute a 64-bit perceptual difference hash (`dHash`) from a `9x8` grayscale area-averaged grid.
///
/// Each bit `row * 8 + col` (MSB-first) is `1` when `luma[row][col] > luma[row][col + 1]`.
/// Returns `0` for empty or malformed frames.
pub fn dhash64(frame: &RgbFrame) -> u64 {
    const COLS: usize = 9;
    const ROWS: usize = 8;

    let w = frame.width as usize;
    let h = frame.height as usize;
    let Some(expected_len) = w.checked_mul(h).and_then(|n| n.checked_mul(3)) else {
        return 0;
    };
    if w == 0 || h == 0 || frame.rgb.len() < expected_len {
        return 0;
    }

    let mut grid = [[0u32; COLS]; ROWS];

    for (gy, row) in grid.iter_mut().enumerate() {
        let y0 = (gy * h) / ROWS;
        let y1 = (((gy + 1) * h) / ROWS).max(y0 + 1).min(h);
        for (gx, cell) in row.iter_mut().enumerate() {
            let x0 = (gx * w) / COLS;
            let x1 = (((gx + 1) * w) / COLS).max(x0 + 1).min(w);

            let mut sum = 0u64;
            let mut count = 0u64;
            for y in y0..y1 {
                let row_offset = y * w * 3;
                for x in x0..x1 {
                    let idx = row_offset + x * 3;
                    let r = u64::from(frame.rgb[idx]);
                    let g = u64::from(frame.rgb[idx + 1]);
                    let b = u64::from(frame.rgb[idx + 2]);
                    // BT.601 integer luma (77 + 150 + 29 = 256).
                    let luma = (77 * r + 150 * g + 29 * b) >> 8;
                    sum += luma;
                    count += 1;
                }
            }
            *cell = sum.checked_div(count).unwrap_or(0) as u32;
        }
    }

    let mut hash = 0u64;
    for row in &grid {
        for col in 0..8 {
            hash <<= 1;
            if row[col] > row[col + 1] {
                hash |= 1;
            }
        }
    }
    hash
}

/// Format a 64-bit `dHash` as a fixed 16-character lowercase hexadecimal string.
pub fn format_dhash64(hash: u64) -> String {
    format!("{hash:016x}")
}

/// Compute [`dhash64`] and format it as a 16-character lowercase hex string for trajectory logs.
pub fn dhash64_hex(frame: &RgbFrame) -> String {
    format_dhash64(dhash64(frame))
}

/// Hamming distance (`0..=64`) between two 64-bit perceptual `dHash` fingerprints.
pub const fn dhash_hamming_distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Wait for a VM's loopback RFB framebuffer to visually settle according to `opts`.
///
/// Implements the CUA settle gate:
/// 1. Initial grace window (`opts.effective_grace_ms()`).
/// 2. Periodic framebuffer polling every `opts.effective_poll_ms()` (clamped to `>= 1 ms`).
/// 3. Consecutive stability window (`opts.effective_stable_ms()`) where consecutive frame diffs
///    stay at or below `opts.effective_threshold()` (ignoring tiny caret/clock jitter).
/// 4. Hard upper bound (`opts.effective_timeout_ms()`), returning `settled: false` if the screen
///    never stabilizes before the timeout.
///
/// Returns the final captured [`RgbFrame`] along with its [`SettleReport`].
pub async fn wait_for_visual_settle(
    client: &mut RfbClient,
    opts: &SettleOptions,
) -> Result<(RgbFrame, SettleReport), RfbError> {
    wait_for_visual_settle_from(client, None, opts).await
}

/// Same as [`wait_for_visual_settle`], but computes the returned [`SettleReport`]'s overall
/// `changed_ratio` and `changed_bbox` against an optional pre-action `baseline` frame.
pub async fn wait_for_visual_settle_from(
    client: &mut RfbClient,
    baseline: Option<&RgbFrame>,
    opts: &SettleOptions,
) -> Result<(RgbFrame, SettleReport), RfbError> {
    let started = Instant::now();
    let grace = Duration::from_millis(u64::from(opts.effective_grace_ms()));
    let poll = Duration::from_millis(u64::from(opts.effective_poll_ms()).max(1));
    let stable_req = Duration::from_millis(u64::from(opts.effective_stable_ms()));
    let timeout = Duration::from_millis(u64::from(opts.effective_timeout_ms()));
    let raw_threshold = opts.effective_threshold();
    let threshold = if raw_threshold.is_finite() {
        raw_threshold.clamp(0.0, 1.0)
    } else {
        lab_core::DEFAULT_SETTLE_THRESHOLD
    };

    let grace_sleep = grace.min(timeout);
    if !grace_sleep.is_zero() {
        tokio::time::sleep(grace_sleep).await;
    }

    let mut prev = client.capture_rgb_frame().await?;
    let mut prev_captured_at = Instant::now();
    let first_post_grace = if baseline.is_none() && !stable_req.is_zero() {
        Some(prev.clone())
    } else {
        None
    };

    let mut settled = stable_req.is_zero();
    // Anchor frame & timestamp at the start of the current stability window so slow-drifting
    // animations (progress bars, fades) cannot falsely settle when adjacent-frame diffs stay
    // below `threshold` while cumulative drift exceeds `threshold`.
    let mut stable_anchor: Option<(RgbFrame, Instant)> = None;

    while !settled {
        let elapsed = started.elapsed();
        if elapsed >= timeout {
            break;
        }
        let sleep_for = poll.min(timeout.saturating_sub(elapsed));
        if !sleep_for.is_zero() {
            tokio::time::sleep(sleep_for).await;
        }
        if started.elapsed() >= timeout {
            break;
        }

        let curr = client.capture_rgb_frame().await?;
        let now = Instant::now();
        let step_diff = diff_frames(&prev, &curr, DEFAULT_PIXEL_DELTA_THRESHOLD);

        if step_diff.changed_ratio <= threshold {
            if let Some((anchor, since)) = &stable_anchor {
                let anchor_diff = diff_frames(anchor, &curr, DEFAULT_PIXEL_DELTA_THRESHOLD);
                if anchor_diff.changed_ratio <= threshold {
                    if now.saturating_duration_since(*since) >= stable_req {
                        prev = curr;
                        settled = true;
                        break;
                    }
                } else {
                    // Cumulative drift exceeded threshold: restart stability window from `curr`.
                    stable_anchor = Some((curr.clone(), now));
                }
            } else {
                if now.saturating_duration_since(prev_captured_at) >= stable_req {
                    prev = curr;
                    settled = true;
                    break;
                }
                stable_anchor = Some((prev.clone(), prev_captured_at));
            }
        } else {
            stable_anchor = None;
        }

        prev = curr;
        prev_captured_at = now;
    }

    let total_diff = if let Some(reference) = baseline.or(first_post_grace.as_ref()) {
        diff_frames(reference, &prev, DEFAULT_PIXEL_DELTA_THRESHOLD)
    } else {
        FrameDiff {
            changed_ratio: 0.0,
            changed_pixels: 0,
            changed_bbox: None,
        }
    };
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    Ok((
        prev,
        SettleReport {
            settled,
            changed_ratio: total_diff.changed_ratio,
            elapsed_ms,
            changed_bbox: total_diff.changed_bbox,
        },
    ))
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::*;
    use crate::{PixelFormat, RFB_VERSION_3_8};

    fn solid_frame(w: u32, h: u32, rgb: [u8; 3]) -> RgbFrame {
        let mut buf = Vec::with_capacity((w as usize) * (h as usize) * 3);
        for _ in 0..(w as usize * h as usize) {
            buf.extend_from_slice(&rgb);
        }
        RgbFrame {
            width: w,
            height: h,
            rgb: buf,
        }
    }

    fn set_pixel(frame: &mut RgbFrame, x: u32, y: u32, rgb: [u8; 3]) {
        let idx = ((y as usize) * (frame.width as usize) + (x as usize)) * 3;
        frame.rgb[idx..idx + 3].copy_from_slice(&rgb);
    }

    #[test]
    fn diff_frames_identical_partial_threshold_and_mismatch() {
        let a = solid_frame(10, 10, [100, 100, 100]);
        let same = diff_frames(&a, &a, DEFAULT_PIXEL_DELTA_THRESHOLD);
        assert_eq!(same.changed_pixels, 0);
        assert!((same.changed_ratio - 0.0).abs() < f32::EPSILON);
        assert_eq!(same.changed_bbox, None);

        // Small noise within threshold is ignored; real change outside threshold is caught.
        let mut b = a.clone();
        set_pixel(&mut b, 0, 0, [105, 100, 100]); // delta 5 <= 8 (ignored)
        set_pixel(&mut b, 2, 3, [200, 100, 100]); // changed
        set_pixel(&mut b, 6, 7, [100, 100, 20]); // changed
        let partial = diff_frames(&a, &b, DEFAULT_PIXEL_DELTA_THRESHOLD);
        assert_eq!(partial.changed_pixels, 2);
        assert!((partial.changed_ratio - 0.02).abs() < 1e-6);
        assert_eq!(
            partial.changed_bbox,
            Some(CropRegion {
                x: 2,
                y: 3,
                w: 5,
                h: 5,
            })
        );

        // With threshold 0, the delta-5 pixel is also counted.
        let strict = diff_frames(&a, &b, 0);
        assert_eq!(strict.changed_pixels, 3);
        assert_eq!(
            strict.changed_bbox,
            Some(CropRegion {
                x: 0,
                y: 0,
                w: 7,
                h: 8,
            })
        );

        // Mismatched dimensions count as 100% changed across the new framebuffer.
        let bigger = solid_frame(20, 15, [0, 0, 0]);
        let mismatch = diff_frames(&a, &bigger, DEFAULT_PIXEL_DELTA_THRESHOLD);
        assert!((mismatch.changed_ratio - 1.0).abs() < f32::EPSILON);
        assert_eq!(mismatch.changed_pixels, 300);
        assert_eq!(
            mismatch.changed_bbox,
            Some(CropRegion {
                x: 0,
                y: 0,
                w: 20,
                h: 15,
            })
        );

        // Empty frames produce zero diff cleanly without dividing by zero.
        let empty = RgbFrame {
            width: 0,
            height: 0,
            rgb: Vec::new(),
        };
        let empty_diff = diff_frames(&empty, &empty, 0);
        assert_eq!(empty_diff.changed_pixels, 0);
        assert_eq!(empty_diff.changed_bbox, None);
    }

    #[test]
    fn dhash64_is_brightness_invariant_gradient_sensitive_and_formats_16_hex() {
        // Horizontal ramp: bright on left -> dark on right => every left > right => u64::MAX.
        let mut desc = solid_frame(90, 80, [0, 0, 0]);
        let mut desc_brighter = solid_frame(90, 80, [0, 0, 0]);
        let mut asc = solid_frame(90, 80, [0, 0, 0]);
        for y in 0..80 {
            for x in 0..90 {
                let v_desc = (200 - x * 2) as u8;
                let v_asc = (20 + x * 2) as u8;
                set_pixel(&mut desc, x, y, [v_desc, v_desc, v_desc]);
                set_pixel(
                    &mut desc_brighter,
                    x,
                    y,
                    [
                        v_desc.saturating_add(15),
                        v_desc.saturating_add(15),
                        v_desc.saturating_add(15),
                    ],
                );
                set_pixel(&mut asc, x, y, [v_asc, v_asc, v_asc]);
            }
        }

        let h_desc = dhash64(&desc);
        let h_desc_brighter = dhash64(&desc_brighter);
        let h_asc = dhash64(&asc);

        assert_eq!(h_desc, u64::MAX);
        assert_eq!(h_desc, h_desc_brighter);
        assert_eq!(h_asc, 0);
        assert_eq!(dhash_hamming_distance(h_desc, h_asc), 64);
        assert_eq!(dhash64_hex(&desc), "ffffffffffffffff");
        assert_eq!(dhash64_hex(&asc), "0000000000000000");

        // Uniform frame and tiny 1x1 / empty frames do not panic.
        assert_eq!(dhash64(&solid_frame(16, 16, [42, 42, 42])), 0);
        assert_eq!(dhash64(&solid_frame(1, 1, [42, 42, 42])), 0);
        assert_eq!(
            dhash64(&RgbFrame {
                width: 0,
                height: 0,
                rgb: Vec::new()
            }),
            0
        );
    }

    /// Spawn a mock RFB 3.8 server that serves the `i`-th frame from `frames` (repeating the last
    /// frame once exhausted) on each `FramebufferUpdateRequest`.
    async fn spawn_frame_sequence_rfb(frames: Vec<RgbFrame>) -> (SocketAddr, Arc<AtomicUsize>) {
        assert!(!frames.is_empty());
        let width = frames[0].width as u16;
        let height = frames[0].height as u16;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captures = Arc::new(AtomicUsize::new(0));
        let captures_srv = captures.clone();

        tokio::spawn(async move {
            let Ok((mut s, _)) = listener.accept().await else {
                return;
            };
            s.write_all(RFB_VERSION_3_8).await.unwrap();
            let mut cver = [0u8; 12];
            s.read_exact(&mut cver).await.unwrap();
            // Security type 1 (None)
            s.write_all(&[1, 1]).await.unwrap();
            assert_eq!(s.read_u8().await.unwrap(), 1);
            s.write_all(&0u32.to_be_bytes()).await.unwrap();
            let _shared = s.read_u8().await.unwrap();

            let mut init = Vec::new();
            init.extend_from_slice(&width.to_be_bytes());
            init.extend_from_slice(&height.to_be_bytes());
            init.extend_from_slice(&PixelFormat::bgra32_le().to_wire());
            init.extend_from_slice(&6u32.to_be_bytes());
            init.extend_from_slice(b"settle");
            s.write_all(&init).await.unwrap();

            while let Ok(msg) = s.read_u8().await {
                match msg {
                    0 => {
                        let mut b = [0u8; 19];
                        if s.read_exact(&mut b).await.is_err() {
                            break;
                        }
                    }
                    2 => {
                        let _ = s.read_u8().await;
                        let Ok(n) = s.read_u16().await else {
                            break;
                        };
                        let mut b = vec![0u8; usize::from(n) * 4];
                        if s.read_exact(&mut b).await.is_err() {
                            break;
                        }
                    }
                    3 => {
                        let mut req = [0u8; 9];
                        if s.read_exact(&mut req).await.is_err() {
                            break;
                        }
                        let idx = captures_srv.fetch_add(1, Ordering::Relaxed);
                        let frame = &frames[idx.min(frames.len() - 1)];
                        let mut out =
                            Vec::with_capacity(16 + (frame.width * frame.height * 4) as usize);
                        out.push(0);
                        out.push(0);
                        out.extend_from_slice(&1u16.to_be_bytes());
                        out.extend_from_slice(&0u16.to_be_bytes());
                        out.extend_from_slice(&0u16.to_be_bytes());
                        out.extend_from_slice(&(frame.width as u16).to_be_bytes());
                        out.extend_from_slice(&(frame.height as u16).to_be_bytes());
                        out.extend_from_slice(&0i32.to_be_bytes());
                        for px in frame.rgb.as_chunks::<3>().0 {
                            out.extend_from_slice(&[px[2], px[1], px[0], 0xff]);
                        }
                        if s.write_all(&out).await.is_err() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
        });

        (addr, captures)
    }

    #[tokio::test]
    async fn wait_for_visual_settle_waits_for_animation_ignores_caret_jitter_and_reports_bbox() {
        // 50x20 = 1000 pixels.
        let baseline = solid_frame(50, 20, [10, 10, 10]);

        // Frame 0 (post-grace): big dialog draws in (10..30, 5..15) => 200 px (20%).
        let mut animating = baseline.clone();
        for y in 5..15 {
            for x in 10..30 {
                set_pixel(&mut animating, x, y, [220, 220, 220]);
            }
        }
        // Frame 1: dialog finishes rendering a button in (12..28, 7..13).
        let mut settled_a = animating.clone();
        for y in 7..13 {
            for x in 12..28 {
                set_pixel(&mut settled_a, x, y, [40, 120, 240]);
            }
        }
        // Frame 2: single blinking caret pixel (1 / 1000 = 0.001 <= threshold 0.005) — ignored!
        let mut settled_b = settled_a.clone();
        set_pixel(&mut settled_b, 14, 9, [255, 255, 255]);

        let (addr, captures) = spawn_frame_sequence_rfb(vec![
            animating,
            settled_a.clone(),
            settled_b.clone(),
            settled_a.clone(),
            settled_b,
        ])
        .await;

        let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(5))
            .await
            .unwrap();
        let opts = SettleOptions {
            grace_ms: Some(15),
            poll_ms: Some(15),
            stable_ms: Some(45),
            timeout_ms: Some(1_000),
            threshold: Some(0.005),
        };

        let (final_frame, report) =
            wait_for_visual_settle_from(&mut client, Some(&baseline), &opts)
                .await
                .unwrap();

        assert!(report.settled, "expected visual settle: {report:?}");
        assert!(captures.load(Ordering::Relaxed) >= 4);
        assert!((report.changed_ratio - 0.2).abs() < 0.005);
        assert_eq!(
            report.changed_bbox,
            Some(CropRegion {
                x: 10,
                y: 5,
                w: 20,
                h: 10,
            })
        );
        assert_eq!(final_frame.width, 50);
        assert_eq!(final_frame.height, 20);
    }

    #[tokio::test]
    async fn wait_for_visual_settle_returns_unsettled_on_hard_timeout() {
        // Every frame completely alternates black <-> white so it never stabilizes.
        let black = solid_frame(20, 20, [0, 0, 0]);
        let white = solid_frame(20, 20, [255, 255, 255]);
        let mut seq = Vec::new();
        for i in 0..32 {
            seq.push(if i % 2 == 0 {
                black.clone()
            } else {
                white.clone()
            });
        }

        let (addr, _) = spawn_frame_sequence_rfb(seq).await;
        let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(5))
            .await
            .unwrap();
        let opts = SettleOptions {
            grace_ms: Some(10),
            poll_ms: Some(15),
            stable_ms: Some(60),
            timeout_ms: Some(80),
            threshold: Some(0.002),
        };

        let (_frame, report) = wait_for_visual_settle(&mut client, &opts).await.unwrap();
        assert!(!report.settled, "expected timeout to report settled=false");
        assert!(report.elapsed_ms >= 70);
    }

    #[tokio::test]
    async fn wait_for_visual_settle_handles_non_finite_thresholds_on_static_frame() {
        let frame = solid_frame(20, 20, [42, 42, 42]);
        let (addr, _) = spawn_frame_sequence_rfb(vec![frame]).await;
        let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(5))
            .await
            .unwrap();

        for bad_threshold in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let opts = SettleOptions {
                grace_ms: Some(5),
                poll_ms: Some(10),
                stable_ms: Some(20),
                timeout_ms: Some(500),
                threshold: Some(bad_threshold),
            };
            let (_frame, report) = wait_for_visual_settle(&mut client, &opts).await.unwrap();
            assert!(
                report.settled,
                "expected static frame to settle when threshold is {bad_threshold}: {report:?}"
            );
        }
    }

    #[tokio::test]
    async fn wait_for_visual_settle_rejects_slow_boiling_frog_drift() {
        // 100x10 = 1000 pixels. Each frame advances a progress bar by 1 pixel (0.001 < 0.0025),
        // so adjacent frames always look "stable", but cumulative drift across 3+ frames exceeds
        // threshold (0.003 > 0.0025) and MUST NOT falsely report `settled == true`.
        let mut seq = Vec::new();
        let mut frame = solid_frame(100, 10, [0, 0, 0]);
        for i in 0..40u32 {
            set_pixel(&mut frame, i % 100, (i / 100) % 10, [255, 255, 255]);
            seq.push(frame.clone());
        }

        let (addr, _) = spawn_frame_sequence_rfb(seq).await;
        let mut client = RfbClient::connect_loopback(addr, None, Duration::from_secs(5))
            .await
            .unwrap();
        let opts = SettleOptions {
            grace_ms: Some(5),
            poll_ms: Some(15),
            stable_ms: Some(60),
            timeout_ms: Some(150),
            threshold: Some(0.0025),
        };
        let (_frame, report) = wait_for_visual_settle(&mut client, &opts).await.unwrap();
        assert!(
            !report.settled,
            "slow cumulative drift must not falsely settle: {report:?}"
        );
    }
}
