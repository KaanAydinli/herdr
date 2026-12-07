//! Glyphs drawn from geometry instead of fonts, as VTE does for box drawing
//! and block elements, so lines join across cells without gaps. Also the
//! machine icons herdrapp shows above the spaces list.

use super::font::{CellMetrics, Raster};

pub(crate) use crate::gui_host::{ICON_CLOUD, ICON_COMPUTER};

pub(crate) fn is_procedural(ch: char) -> bool {
    matches!(ch, '\u{2500}'..='\u{259F}') || ch == ICON_COMPUTER || ch == ICON_CLOUD
}

struct Canvas {
    width: u32,
    height: u32,
    alpha: Vec<f32>,
}

impl Canvas {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            alpha: vec![0.0; (width * height) as usize],
        }
    }

    fn fill(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, value: f32) {
        let x0 = x0.clamp(0, self.width as i32) as u32;
        let x1 = x1.clamp(0, self.width as i32) as u32;
        let y0 = y0.clamp(0, self.height as i32) as u32;
        let y1 = y1.clamp(0, self.height as i32) as u32;
        for y in y0..y1 {
            for x in x0..x1 {
                let a = &mut self.alpha[(y * self.width + x) as usize];
                *a = a.max(value);
            }
        }
    }

    /// Antialiased coverage of `inside(x, y) -> signed distance` (negative inside).
    fn shape(&mut self, sdf: impl Fn(f32, f32) -> f32) {
        const SAMPLES: u32 = 4;
        for y in 0..self.height {
            for x in 0..self.width {
                let mut hits = 0;
                for sy in 0..SAMPLES {
                    for sx in 0..SAMPLES {
                        let px = x as f32 + (sx as f32 + 0.5) / SAMPLES as f32;
                        let py = y as f32 + (sy as f32 + 0.5) / SAMPLES as f32;
                        if sdf(px, py) <= 0.0 {
                            hits += 1;
                        }
                    }
                }
                if hits > 0 {
                    let value = hits as f32 / (SAMPLES * SAMPLES) as f32;
                    let a = &mut self.alpha[(y * self.width + x) as usize];
                    *a = a.max(value);
                }
            }
        }
    }

    fn into_raster(self) -> Raster {
        Raster {
            left: 0,
            top: 0,
            width: self.width,
            height: self.height,
            rgba: self
                .alpha
                .iter()
                .flat_map(|a| [255, 255, 255, (a.clamp(0.0, 1.0) * 255.0).round() as u8])
                .collect(),
            color: false,
        }
    }
}

fn segment_distance(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (dx, dy) = (bx - ax, by - ay);
    let length = dx * dx + dy * dy;
    let t = if length == 0.0 {
        0.0
    } else {
        (((px - ax) * dx + (py - ay) * dy) / length).clamp(0.0, 1.0)
    };
    let (cx, cy) = (ax + t * dx, ay + t * dy);
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

// Arms: up, right, down, left. 0 none, 1 light, 2 heavy, 3 double.
const LINES: [[u8; 4]; 76] = [
    [0, 1, 0, 1],
    [0, 2, 0, 2],
    [1, 0, 1, 0],
    [2, 0, 2, 0], // ─ ━ │ ┃
    [0, 1, 0, 1],
    [0, 2, 0, 2],
    [1, 0, 1, 0],
    [2, 0, 2, 0], // dashed (triple)
    [0, 1, 0, 1],
    [0, 2, 0, 2],
    [1, 0, 1, 0],
    [2, 0, 2, 0], // dashed (quadruple)
    [0, 1, 1, 0],
    [0, 2, 1, 0],
    [0, 1, 2, 0],
    [0, 2, 2, 0], // ┌ ┍ ┎ ┏
    [0, 0, 1, 1],
    [0, 0, 1, 2],
    [0, 0, 2, 1],
    [0, 0, 2, 2], // ┐ ┑ ┒ ┓
    [1, 1, 0, 0],
    [1, 2, 0, 0],
    [2, 1, 0, 0],
    [2, 2, 0, 0], // └ ┕ ┖ ┗
    [1, 0, 0, 1],
    [1, 0, 0, 2],
    [2, 0, 0, 1],
    [2, 0, 0, 2], // ┘ ┙ ┚ ┛
    [1, 1, 1, 0],
    [1, 2, 1, 0],
    [2, 1, 1, 0],
    [1, 1, 2, 0], // ├ ┝ ┞ ┟
    [2, 1, 2, 0],
    [2, 2, 1, 0],
    [1, 2, 2, 0],
    [2, 2, 2, 0], // ┠ ┡ ┢ ┣
    [1, 0, 1, 1],
    [1, 0, 1, 2],
    [2, 0, 1, 1],
    [1, 0, 2, 1], // ┤ ┥ ┦ ┧
    [2, 0, 2, 1],
    [2, 0, 1, 2],
    [1, 0, 2, 2],
    [2, 0, 2, 2], // ┨ ┩ ┪ ┫
    [0, 1, 1, 1],
    [0, 1, 1, 2],
    [0, 2, 1, 1],
    [0, 2, 1, 2], // ┬ ┭ ┮ ┯
    [0, 1, 2, 1],
    [0, 1, 2, 2],
    [0, 2, 2, 1],
    [0, 2, 2, 2], // ┰ ┱ ┲ ┳
    [1, 1, 0, 1],
    [1, 1, 0, 2],
    [1, 2, 0, 1],
    [1, 2, 0, 2], // ┴ ┵ ┶ ┷
    [2, 1, 0, 1],
    [2, 1, 0, 2],
    [2, 2, 0, 1],
    [2, 2, 0, 2], // ┸ ┹ ┺ ┻
    [1, 1, 1, 1],
    [1, 1, 1, 2],
    [1, 2, 1, 1],
    [1, 2, 1, 2], // ┼ ┽ ┾ ┿
    [2, 1, 1, 1],
    [1, 1, 2, 1],
    [2, 1, 2, 1],
    [2, 1, 1, 2], // ╀ ╁ ╂ ╃
    [2, 2, 1, 1],
    [1, 1, 2, 2],
    [1, 2, 2, 1],
    [2, 2, 1, 2], // ╄ ╅ ╆ ╇
    [1, 2, 2, 2],
    [2, 1, 2, 2],
    [2, 2, 2, 1],
    [2, 2, 2, 2], // ╈ ╉ ╊ ╋
];

const DOUBLES: [[u8; 4]; 29] = [
    [0, 3, 0, 3],
    [3, 0, 3, 0], // ═ ║
    [0, 3, 1, 0],
    [0, 1, 3, 0],
    [0, 3, 3, 0], // ╒ ╓ ╔
    [0, 0, 1, 3],
    [0, 0, 3, 1],
    [0, 0, 3, 3], // ╕ ╖ ╗
    [1, 3, 0, 0],
    [3, 1, 0, 0],
    [3, 3, 0, 0], // ╘ ╙ ╚
    [1, 0, 0, 3],
    [3, 0, 0, 1],
    [3, 0, 0, 3], // ╛ ╜ ╝
    [1, 3, 1, 0],
    [3, 1, 3, 0],
    [3, 3, 3, 0], // ╞ ╟ ╠
    [1, 0, 1, 3],
    [3, 0, 3, 1],
    [3, 0, 3, 3], // ╡ ╢ ╣
    [0, 3, 1, 3],
    [0, 1, 3, 1],
    [0, 3, 3, 3], // ╤ ╥ ╦
    [1, 3, 0, 3],
    [3, 1, 0, 1],
    [3, 3, 0, 3], // ╧ ╨ ╩
    [1, 3, 1, 3],
    [3, 1, 3, 1],
    [3, 3, 3, 3], // ╪ ╫ ╬
];

const HALVES: [[u8; 4]; 12] = [
    [0, 0, 0, 1],
    [1, 0, 0, 0],
    [0, 1, 0, 0],
    [0, 0, 1, 0], // ╴ ╵ ╶ ╷
    [0, 0, 0, 2],
    [2, 0, 0, 0],
    [0, 2, 0, 0],
    [0, 0, 2, 0], // ╸ ╹ ╺ ╻
    [0, 2, 0, 1],
    [1, 0, 2, 0],
    [0, 1, 0, 2],
    [2, 0, 1, 0], // ╼ ╽ ╾ ╿
];

struct Strokes {
    light: i32,
    heavy: i32,
}

impl Strokes {
    fn new(metrics: &CellMetrics) -> Self {
        let light = ((metrics.pitch_x * 0.11).round() as i32).max(1);
        Self {
            light,
            heavy: light * 2,
        }
    }

    fn width(&self, weight: u8) -> i32 {
        match weight {
            2 => self.heavy,
            _ => self.light,
        }
    }
}

fn draw_arms(canvas: &mut Canvas, arms: [u8; 4], strokes: &Strokes) {
    let w = canvas.width as i32;
    let h = canvas.height as i32;
    let [up, right, down, left] = arms;
    let vertical = up.max(down);
    let horizontal = left.max(right);
    // Line centres, chosen so a stroke of width t starts at (size - t) / 2.
    let vx = |t: i32| (w - t) / 2;
    let hy = |t: i32| (h - t) / 2;
    let double_gap = strokes.light;
    let single = |canvas: &mut Canvas, weight: u8, arm: usize| {
        let t = strokes.width(weight);
        // Extend into the centre far enough to meet the widest crossing stroke.
        let cross_v = strokes.width(vertical.max(1));
        let cross_h = strokes.width(horizontal.max(1));
        match arm {
            0 => canvas.fill(vx(t), 0, vx(t) + t, hy(cross_h) + cross_h, 1.0),
            1 => canvas.fill(vx(cross_v), hy(t), w, hy(t) + t, 1.0),
            2 => canvas.fill(vx(t), hy(cross_h), vx(t) + t, h, 1.0),
            _ => canvas.fill(0, hy(t), vx(cross_v) + cross_v, hy(t) + t, 1.0),
        }
    };
    let double = |canvas: &mut Canvas, arm: usize| {
        let t = strokes.light;
        let offset = t + double_gap;
        let cx = vx(t);
        let cy = hy(t);
        match arm {
            0 => {
                canvas.fill(
                    cx - offset / 2 - t / 2,
                    0,
                    cx - offset / 2 - t / 2 + t,
                    cy + offset,
                    1.0,
                );
                canvas.fill(
                    cx + offset / 2 + t / 2,
                    0,
                    cx + offset / 2 + t / 2 + t,
                    cy + offset,
                    1.0,
                );
            }
            2 => {
                canvas.fill(
                    cx - offset / 2 - t / 2,
                    cy - offset + t,
                    cx - offset / 2 - t / 2 + t,
                    h,
                    1.0,
                );
                canvas.fill(
                    cx + offset / 2 + t / 2,
                    cy - offset + t,
                    cx + offset / 2 + t / 2 + t,
                    h,
                    1.0,
                );
            }
            1 => {
                canvas.fill(
                    cx - offset + t,
                    cy - offset / 2 - t / 2,
                    w,
                    cy - offset / 2 - t / 2 + t,
                    1.0,
                );
                canvas.fill(
                    cx - offset + t,
                    cy + offset / 2 + t / 2,
                    w,
                    cy + offset / 2 + t / 2 + t,
                    1.0,
                );
            }
            _ => {
                canvas.fill(
                    0,
                    cy - offset / 2 - t / 2,
                    cx + offset,
                    cy - offset / 2 - t / 2 + t,
                    1.0,
                );
                canvas.fill(
                    0,
                    cy + offset / 2 + t / 2,
                    cx + offset,
                    cy + offset / 2 + t / 2 + t,
                    1.0,
                );
            }
        }
    };
    for (arm, weight) in arms.into_iter().enumerate() {
        match weight {
            0 => {}
            3 => double(canvas, arm),
            weight => single(canvas, weight, arm),
        }
    }
}

fn draw_dashes(canvas: &mut Canvas, horizontal: bool, heavy: bool, count: i32, strokes: &Strokes) {
    let t = if heavy { strokes.heavy } else { strokes.light };
    let w = canvas.width as i32;
    let h = canvas.height as i32;
    let length = if horizontal { w } else { h };
    for i in 0..count {
        let start = length * i / count;
        let end = length * (i + 1) / count;
        let gap = ((end - start) / 3).max(1);
        let (a, b) = (start + gap / 2, end - (gap - gap / 2));
        if horizontal {
            canvas.fill(a, (h - t) / 2, b, (h - t) / 2 + t, 1.0);
        } else {
            canvas.fill((w - t) / 2, a, (w - t) / 2 + t, b, 1.0);
        }
    }
}

fn draw_arc(canvas: &mut Canvas, ch: char, strokes: &Strokes) {
    let w = canvas.width as f32;
    let h = canvas.height as f32;
    let t = strokes.light as f32;
    let cx = (canvas.width as i32 - strokes.light) as f32 / 2.0 + t / 2.0;
    let cy = (canvas.height as i32 - strokes.light) as f32 / 2.0 + t / 2.0;
    let r = (w.min(h) / 2.0).max(t);
    // Corner circle centre and which edges the two straight parts reach.
    let (ox, oy, to_x, to_y) = match ch {
        '╭' => (cx + r, cy + r, w, h),
        '╮' => (cx - r, cy + r, 0.0, h),
        '╯' => (cx - r, cy - r, 0.0, 0.0),
        _ => (cx + r, cy - r, w, 0.0),
    };
    canvas.shape(|px, py| {
        // Inside the corner quadrant: distance to the circle.
        let in_x = if to_x > cx {
            px >= cx && px <= ox
        } else {
            px <= cx && px >= ox
        };
        let in_y = if to_y > cy {
            py >= cy && py <= oy
        } else {
            py <= cy && py >= oy
        };
        let arc = if in_x && in_y {
            (((px - ox).powi(2) + (py - oy).powi(2)).sqrt() - r).abs()
        } else {
            f32::MAX
        };
        let horizontal = segment_distance(px, py, ox, cy, to_x, cy);
        let vertical = segment_distance(px, py, cx, oy, cx, to_y);
        arc.min(horizontal).min(vertical) - t / 2.0
    });
}

fn draw_diagonal(canvas: &mut Canvas, ch: char, strokes: &Strokes) {
    let w = canvas.width as f32;
    let h = canvas.height as f32;
    let t = strokes.light as f32;
    canvas.shape(|px, py| {
        let rising = segment_distance(px, py, 0.0, h, w, 0.0);
        let falling = segment_distance(px, py, 0.0, 0.0, w, h);
        let d = match ch {
            '╱' => rising,
            '╲' => falling,
            _ => rising.min(falling),
        };
        d - t / 2.0
    });
}

fn draw_block(canvas: &mut Canvas, ch: char) {
    let w = canvas.width as i32;
    let h = canvas.height as i32;
    let eighth_h = |k: i32| (h * k + 4) / 8;
    let eighth_w = |k: i32| (w * k + 4) / 8;
    let (hw, hh) = (w / 2, h / 2);
    match ch {
        '▀' => canvas.fill(0, 0, w, hh, 1.0),
        '▁'..='▇' => {
            let k = ch as i32 - '▀' as i32;
            canvas.fill(0, h - eighth_h(k), w, h, 1.0);
        }
        '█' => canvas.fill(0, 0, w, h, 1.0),
        '▉'..='▏' => {
            let k = 8 - (ch as i32 - '█' as i32);
            canvas.fill(0, 0, eighth_w(k), h, 1.0);
        }
        '▐' => canvas.fill(hw, 0, w, h, 1.0),
        '░' => canvas.fill(0, 0, w, h, 0.25),
        '▒' => canvas.fill(0, 0, w, h, 0.5),
        '▓' => canvas.fill(0, 0, w, h, 0.75),
        '▔' => canvas.fill(0, 0, w, eighth_h(1), 1.0),
        '▕' => canvas.fill(w - eighth_w(1), 0, w, h, 1.0),
        _ => {
            // Quadrants: upper-left, upper-right, lower-left, lower-right.
            let quads: [bool; 4] = match ch {
                '▖' => [false, false, true, false],
                '▗' => [false, false, false, true],
                '▘' => [true, false, false, false],
                '▙' => [true, false, true, true],
                '▚' => [true, false, false, true],
                '▛' => [true, true, true, false],
                '▜' => [true, true, false, true],
                '▝' => [false, true, false, false],
                '▞' => [false, true, true, false],
                '▟' => [false, true, true, true],
                _ => [false; 4],
            };
            let rects = [
                (0, 0, hw, hh),
                (hw, 0, w, hh),
                (0, hh, hw, h),
                (hw, hh, w, h),
            ];
            for (on, (x0, y0, x1, y1)) in quads.into_iter().zip(rects) {
                if on {
                    canvas.fill(x0, y0, x1, y1, 1.0);
                }
            }
        }
    }
}

fn rounded_box_sdf(px: f32, py: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hw - r);
    let qy = (py - cy).abs() - (hh - r);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - r
}

/// A monitor on a stand, two cells wide.
fn draw_computer(canvas: &mut Canvas, metrics: &CellMetrics) {
    let w = canvas.width as f32;
    let size = metrics.pixel_size;
    let t = (size / 11.0).max(1.2);
    let cx = w / 2.0;
    let mid = metrics.ascent as f32 - size * 0.36;
    let hw = size * 0.46;
    let hh = size * 0.30;
    let screen_top = mid - hh;
    let screen_bottom = mid + hh;
    let foot = screen_bottom + size * 0.2;
    canvas.shape(|px, py| {
        let screen = rounded_box_sdf(px, py, cx, mid, hw, hh, t * 1.2).abs() - t / 2.0;
        let neck = segment_distance(px, py, cx, screen_bottom, cx, foot) - t / 2.0;
        let base = segment_distance(px, py, cx - hw * 0.45, foot, cx + hw * 0.45, foot) - t / 2.0;
        let _ = screen_top;
        screen.min(neck).min(base)
    });
}

/// A cloud outline, two cells wide.
fn draw_cloud(canvas: &mut Canvas, metrics: &CellMetrics) {
    let w = canvas.width as f32;
    let size = metrics.pixel_size;
    let t = (size / 11.0).max(1.2);
    let cx = w / 2.0;
    let base = metrics.ascent as f32 - size * 0.08;
    let circle =
        |px: f32, py: f32, x: f32, y: f32, r: f32| ((px - x).powi(2) + (py - y).powi(2)).sqrt() - r;
    let big = size * 0.27;
    let small = size * 0.19;
    let left = cx - size * 0.28;
    let right = cx + size * 0.30;
    canvas.shape(|px, py| {
        let body = circle(px, py, cx - size * 0.02, base - size * 0.33, big)
            .min(circle(px, py, left, base - small, small))
            .min(circle(px, py, right, base - small * 0.95, small * 0.95))
            .min(rounded_box_sdf(
                px,
                py,
                (left + right) / 2.0,
                base - small * 0.5,
                (right - left) / 2.0,
                small * 0.5,
                0.0,
            ));
        body.abs() - t / 2.0
    });
}

/// Rasterizes a procedural glyph for a span of `cells` cells.
pub(crate) fn rasterize(ch: char, metrics: &CellMetrics, cells: u32) -> Option<Raster> {
    let strokes = Strokes::new(metrics);
    let code = ch as u32;
    if ch == ICON_COMPUTER || ch == ICON_CLOUD {
        let mut canvas = Canvas::new(metrics.width * 2, metrics.height);
        if ch == ICON_COMPUTER {
            draw_computer(&mut canvas, metrics);
        } else {
            draw_cloud(&mut canvas, metrics);
        }
        return Some(canvas.into_raster());
    }
    let mut canvas = Canvas::new(metrics.width * cells.max(1), metrics.height);
    match code {
        0x2504..=0x250B => {
            let i = code - 0x2504;
            let count = if i < 4 { 3 } else { 4 };
            draw_dashes(&mut canvas, i % 4 < 2, i % 2 == 1, count, &strokes);
        }
        0x254C..=0x254F => {
            let i = code - 0x254C;
            draw_dashes(&mut canvas, i < 2, i % 2 == 1, 2, &strokes);
        }
        0x2500..=0x254B => draw_arms(&mut canvas, LINES[(code - 0x2500) as usize], &strokes),
        0x2550..=0x256C => draw_arms(&mut canvas, DOUBLES[(code - 0x2550) as usize], &strokes),
        0x256D..=0x2570 => draw_arc(&mut canvas, ch, &strokes),
        0x2571..=0x2573 => draw_diagonal(&mut canvas, ch, &strokes),
        0x2574..=0x257F => draw_arms(&mut canvas, HALVES[(code - 0x2574) as usize], &strokes),
        0x2580..=0x259F => draw_block(&mut canvas, ch),
        _ => return None,
    }
    Some(canvas.into_raster())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics() -> CellMetrics {
        CellMetrics {
            width: 14,
            height: 31,
            pitch_x: 14.0,
            pitch_y: 31.0,
            ascent: 24,
            underline_offset: 27,
            stroke: 2,
            pixel_size: 24.2,
        }
    }

    fn alpha(raster: &Raster, x: u32, y: u32) -> u8 {
        raster.rgba[((y * raster.width + x) * 4 + 3) as usize]
    }

    #[test]
    fn horizontal_and_vertical_lines_span_the_cell_and_meet_in_the_middle() {
        let m = metrics();
        let h = rasterize('─', &m, 1).expect("line");
        assert_eq!(alpha(&h, 0, 15), 255);
        assert_eq!(alpha(&h, 13, 15), 255);
        assert_eq!(alpha(&h, 7, 0), 0);
        let cross = rasterize('┼', &m, 1).expect("cross");
        assert_eq!(alpha(&cross, 7, 0), 255);
        assert_eq!(alpha(&cross, 7, 30), 255);
        assert_eq!(alpha(&cross, 0, 15), 255);
        let corner = rasterize('└', &m, 1).expect("corner");
        assert_eq!(alpha(&corner, 7, 0), 255);
        assert_eq!(alpha(&corner, 13, 15), 255);
        assert_eq!(alpha(&corner, 0, 15), 0);
        assert_eq!(alpha(&corner, 7, 30), 0);
    }

    #[test]
    fn blocks_cover_their_fraction() {
        let m = metrics();
        let half = rasterize('▐', &m, 1).expect("block");
        assert_eq!(alpha(&half, 0, 5), 0);
        assert_eq!(alpha(&half, 13, 5), 255);
        let eighth = rasterize('▏', &m, 1).expect("block");
        assert_eq!(alpha(&eighth, 0, 5), 255);
        assert_eq!(alpha(&eighth, 5, 5), 0);
    }

    #[test]
    fn icons_are_two_cells_wide_and_not_empty() {
        let m = metrics();
        for icon in [ICON_COMPUTER, ICON_CLOUD] {
            let raster = rasterize(icon, &m, 1).expect("icon");
            assert_eq!(raster.width, 28);
            assert!(raster.rgba.chunks_exact(4).any(|px| px[3] > 200));
        }
    }
}
