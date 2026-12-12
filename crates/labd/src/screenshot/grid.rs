//! Coordinate alignment grid overlay and embedded 5x7 bitmap pixel labels for screenshots.

/// Major labeled grid spacing in full-screen pixels.
const MAJOR_GRID_STEP: u32 = 100;

/// Minor unlabeled grid spacing in full-screen pixels.
const MINOR_GRID_STEP: u32 = 50;

#[inline]
fn blend_pixel(
    rgb: &mut [u8],
    width: u32,
    height: u32,
    x: u32,
    y: u32,
    color: [u8; 3],
    alpha: u16,
) {
    if x >= width || y >= height {
        return;
    }
    let idx = ((y as usize) * (width as usize) + (x as usize)) * 3;
    let inv = 255 - alpha;
    for ch in 0..3 {
        let blended = (u16::from(rgb[idx + ch]) * inv + u16::from(color[ch]) * alpha) / 255;
        rgb[idx + ch] = blended as u8;
    }
}

/// Overlay 50px minor + 100px major grid lines and full-screen pixel coordinate labels.
pub(super) fn draw_coordinate_grid(
    rgb: &mut [u8],
    width: u32,
    height: u32,
    origin_x: u32,
    origin_y: u32,
) {
    const MINOR_COLOR: [u8; 3] = [0, 210, 220];
    const MAJOR_COLOR: [u8; 3] = [255, 80, 40];
    const MINOR_ALPHA: u16 = 52; // ~20%
    const MAJOR_ALPHA: u16 = 148; // ~58%

    // Vertical grid lines (aligned to full-screen multiples of 50 / 100).
    let first_x = align_up(origin_x, MINOR_GRID_STEP);
    let end_x = origin_x.saturating_add(width);
    let mut gx = first_x;
    while gx < end_x {
        let lx = gx - origin_x;
        let major = gx.is_multiple_of(MAJOR_GRID_STEP);
        let (color, alpha) = if major {
            (MAJOR_COLOR, MAJOR_ALPHA)
        } else {
            (MINOR_COLOR, MINOR_ALPHA)
        };
        for ly in 0..height {
            blend_pixel(rgb, width, height, lx, ly, color, alpha);
        }
        gx = gx.saturating_add(MINOR_GRID_STEP);
    }

    // Horizontal grid lines (aligned to full-screen multiples of 50 / 100).
    let first_y = align_up(origin_y, MINOR_GRID_STEP);
    let end_y = origin_y.saturating_add(height);
    let mut gy = first_y;
    while gy < end_y {
        let ly = gy - origin_y;
        let major = gy.is_multiple_of(MAJOR_GRID_STEP);
        let (color, alpha) = if major {
            (MAJOR_COLOR, MAJOR_ALPHA)
        } else {
            (MINOR_COLOR, MINOR_ALPHA)
        };
        for lx in 0..width {
            blend_pixel(rgb, width, height, lx, ly, color, alpha);
        }
        gy = gy.saturating_add(MINOR_GRID_STEP);
    }

    // Draw top-edge X coordinate labels at every 100px major vertical line.
    let mut gx = align_up(origin_x, MAJOR_GRID_STEP);
    while gx < end_x {
        let lx = gx - origin_x;
        let label = gx.to_string();
        draw_label_pill(rgb, width, height, lx.saturating_add(2), 2, &label);
        gx = gx.saturating_add(MAJOR_GRID_STEP);
    }

    // Draw left-edge Y coordinate labels at every 100px major horizontal line.
    let first_major_x_local = align_up(origin_x, MAJOR_GRID_STEP).saturating_sub(origin_x);
    let mut gy = align_up(origin_y, MAJOR_GRID_STEP);
    while gy < end_y {
        let ly = gy - origin_y;
        // Skip any top-left Y pill that would overlap the first top-edge X pill (e.g. uncropped
        // (0,0) or cropped (100,100) where a major X label sits at local x < 36).
        if ly >= 14 || first_major_x_local >= 36 {
            let label = gy.to_string();
            draw_label_pill(rgb, width, height, 2, ly.saturating_add(2), &label);
        }
        gy = gy.saturating_add(MAJOR_GRID_STEP);
    }
}

fn align_up(val: u32, step: u32) -> u32 {
    let rem = val % step;
    if rem == 0 {
        val
    } else {
        val.saturating_add(step - rem)
    }
}

/// 5x7 bitmap font for digits `'0'..='9'` and `','` (each row uses bits 4..=0 left-to-right).
fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch {
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        ',' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00100, 0b01000,
        ],
        _ => [0; 7],
    }
}

fn draw_label_pill(rgb: &mut [u8], width: u32, height: u32, x: u32, y: u32, text: &str) {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return;
    }
    let text_w = (chars.len() as u32) * 6 - 1;
    let pad = 2u32;
    let box_w = text_w + pad * 2;
    let box_h = 7 + pad * 2;
    if x >= width || y >= height {
        return;
    }

    // Dark translucent backdrop so labels stay readable on both white and dark desktops.
    for dy in 0..box_h {
        for dx in 0..box_w {
            blend_pixel(rgb, width, height, x + dx, y + dy, [12, 12, 16], 205);
        }
    }

    // Crisp bright yellow/white digits.
    for (ci, ch) in chars.iter().enumerate() {
        let g = glyph_5x7(*ch);
        let gx = x + pad + (ci as u32) * 6;
        for (ry, row_bits) in g.iter().enumerate() {
            for rx in 0..5u32 {
                if (row_bits & (1 << (4 - rx))) != 0 {
                    blend_pixel(
                        rgb,
                        width,
                        height,
                        gx + rx,
                        y + pad + (ry as u32),
                        [255, 245, 160],
                        255,
                    );
                }
            }
        }
    }
}
