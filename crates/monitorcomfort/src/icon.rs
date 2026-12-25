/// Straight RGBA8 image buffer rendered at runtime for tray and window icons.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaImage {
    /// Converts RGBA8 pixels to network-byte-order ARGB32 (used by Linux `StatusNotifierItem` / `ksni`).
    pub fn to_argb32(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.pixels.len());
        for px in self.pixels.as_chunks::<4>().0 {
            out.push(px[3]);
            out.push(px[0]);
            out.push(px[1]);
            out.push(px[2]);
        }
        out
    }

    /// Converts RGBA8 pixels to BGRA8 (used by Win32 32-bit DIB sections and `HICON`).
    pub fn to_bgra8(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.pixels.len());
        for px in self.pixels.as_chunks::<4>().0 {
            out.push(px[2]);
            out.push(px[1]);
            out.push(px[0]);
            out.push(px[3]);
        }
        out
    }
}

const TILE_RGB: [f32; 3] = [
    0x24 as f32 / 255.0,
    0x3B as f32 / 255.0,
    0x5A as f32 / 255.0,
];
const SUN_RGB: [f32; 3] = [
    0xF2 as f32 / 255.0,
    0xA9 as f32 / 255.0,
    0x3B as f32 / 255.0,
];
const PAUSED_SUN_RGB: [f32; 3] = [
    0x9A as f32 / 255.0,
    0xA3 as f32 / 255.0,
    0xAD as f32 / 255.0,
];
const WHITE_RGB: [f32; 3] = [1.0, 1.0, 1.0];

/// Renders the `MonitorComfort` sunset-over-horizon icon at `size × size` with 4×4 supersampling.
pub fn render_app_icon(size: u32, paused: bool) -> RgbaImage {
    let size = size.max(1);
    let mut pixels = vec![0_u8; (size as usize) * (size as usize) * 4];
    let sun_rgb = if paused { PAUSED_SUN_RGB } else { SUN_RGB };
    let scale = 32.0 / size as f32;

    for y in 0..size {
        for x in 0..size {
            let mut acc_r = 0.0_f32;
            let mut acc_g = 0.0_f32;
            let mut acc_b = 0.0_f32;
            let mut acc_a = 0.0_f32;

            for sy in 0..4 {
                for sx in 0..4 {
                    let sample_u = (x as f32 + (sx as f32 + 0.5) * 0.25) * scale;
                    let sample_v = (y as f32 + (sy as f32 + 0.5) * 0.25) * scale;
                    let [red, green, blue, alpha_s] = sample_icon(sample_u, sample_v, sun_rgb);
                    acc_r += red * alpha_s;
                    acc_g += green * alpha_s;
                    acc_b += blue * alpha_s;
                    acc_a += alpha_s;
                }
            }

            let alpha = (acc_a / 16.0).clamp(0.0, 1.0);
            let idx = ((y * size + x) * 4) as usize;
            if alpha > 0.0 {
                let inv = 1.0 / (alpha * 16.0);
                pixels[idx] = to_u8(acc_r * inv);
                pixels[idx + 1] = to_u8(acc_g * inv);
                pixels[idx + 2] = to_u8(acc_b * inv);
                pixels[idx + 3] = to_u8(alpha);
            }
        }
    }

    RgbaImage {
        width: size,
        height: size,
        pixels,
    }
}

/// Evaluates the icon at coordinates `(u, v)` in the canonical `32×32` design space.
fn sample_icon(u: f32, v: f32, sun_rgb: [f32; 3]) -> [f32; 4] {
    let mut color = [0.0_f32; 4];

    // Rounded background tile: (1, 1) to (31, 31) with corner radius 7.
    if inside_rounded_rect(u, v, 1.0, 1.0, 31.0, 31.0, 7.0) {
        color = [TILE_RGB[0], TILE_RGB[1], TILE_RGB[2], 1.0];
    }

    // Sun semi-circle centered at (16, 20), radius 9, clipped to v < 20.
    let dx = u - 16.0;
    let dy = v - 20.0;
    if v < 20.0 && (dx * dx + dy * dy) <= 81.0 {
        color = [sun_rgb[0], sun_rgb[1], sun_rgb[2], 1.0];
    }

    // Horizon bars: rounded-cap capsules with stroke width 2 (radius 1).
    let on_bar1 = inside_capsule(u, v, 6.0, 21.5, 26.0, 21.5, 1.0);
    let on_bar2 = inside_capsule(u, v, 10.0, 25.5, 22.0, 25.5, 1.0);
    if on_bar1 || on_bar2 {
        color = [WHITE_RGB[0], WHITE_RGB[1], WHITE_RGB[2], 1.0];
    }

    color
}

fn inside_rounded_rect(
    x: f32,
    y: f32,
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
    r: f32,
) -> bool {
    if x < min_x || x > max_x || y < min_y || y > max_y {
        return false;
    }
    let cx = x.clamp(min_x + r, max_x - r);
    let cy = y.clamp(min_y + r, max_y - r);
    let dx = x - cx;
    let dy = y - cy;
    (dx * dx + dy * dy) <= (r * r)
}

fn inside_capsule(x: f32, y: f32, ax: f32, ay: f32, bx: f32, by: f32, radius: f32) -> bool {
    let abx = bx - ax;
    let aby = by - ay;
    let len_sq = abx * abx + aby * aby;
    let t = if len_sq > 0.0 {
        (((x - ax) * abx + (y - ay) * aby) / len_sq).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let px = ax + t * abx;
    let py = ay + t * aby;
    let dx = x - px;
    let dy = y - py;
    (dx * dx + dy * dy) <= (radius * radius)
}

fn to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(img: &RgbaImage, x: u32, y: u32) -> [u8; 4] {
        let idx = ((y * img.width + x) * 4) as usize;
        [
            img.pixels[idx],
            img.pixels[idx + 1],
            img.pixels[idx + 2],
            img.pixels[idx + 3],
        ]
    }

    #[test]
    fn renders_32_and_64_icons_with_expected_features() {
        let active = render_app_icon(32, false);
        assert_eq!(active.pixels.len(), 32 * 32 * 4);
        // Top-left corner outside rounded tile is transparent.
        assert_eq!(pixel(&active, 0, 0)[3], 0);
        // Center of sun (16, 15) is amber #F2A93B.
        assert_eq!(pixel(&active, 16, 15), [0xF2, 0xA9, 0x3B, 0xFF]);
        // Center of upper horizon bar (16, 21) is white.
        assert_eq!(pixel(&active, 16, 21), [0xFF, 0xFF, 0xFF, 0xFF]);

        let paused = render_app_icon(64, true);
        assert_eq!(paused.pixels.len(), 64 * 64 * 4);
        // Sun center in paused state is muted grey #9AA3AD.
        assert_eq!(pixel(&paused, 32, 30), [0x9A, 0xA3, 0xAD, 0xFF]);
        assert_eq!(paused.to_argb32().len(), paused.pixels.len());
        assert_eq!(paused.to_bgra8().len(), paused.pixels.len());
    }
}
