//! `render_chart`: the PNG of small multiples for the `/iz log` modal, pixel for pixel what Pillow draws.
//!
//! Text is Pillow's default font (Aileron Regular, embedded) rasterised by FreeType with the same load flags and
//! the same pen/rounding rules as `ImageDraw.text`; lines are Pillow's wide lines (a polygon of four edges), dots
//! its ellipse fill, and the 2x picture is reduced with the Lanczos filter ported in `imaging::resample`. Checked
//! against Pillow output in the tests (`tests/fixtures/health_chart`).
use super::probe::Values;
use crate::imaging::{draw::{fill_ellipse, fill_polygon}, ops::rgb_bytes, resample::{resample_raw, Filter}, Gray, Rgba};
use chrono::{TimeZone, Utc};

pub const SURFACE: [u8; 3] = [0xfc, 0xfc, 0xfb];
pub const INK: [u8; 3] = [0x0b, 0x0b, 0x0b];
pub const MUTED: [u8; 3] = [0x52, 0x51, 0x4e];
pub const GRID: [u8; 3] = [0xe6, 0xe5, 0xe1];
pub const SERIES: [u8; 3] = [0x2a, 0x78, 0xd6];
pub const CRITICAL: [u8; 3] = [0xd0, 0x3b, 0x3b];

/// (key, title, unit, threshold key, "above" or "below" is bad)
pub const PANELS: [(&str, &str, &str, Option<&str>, &str); 3] = [
    ("bot_mb", "Bot memory", "MB", Some("bot_mb"), "above"),
    ("sys_cpu", "Container CPU", "%", None, "above"),
    ("free_pct", "Free memory", "%", Some("free_pct"), "below"),
];

/// Smallest 4 x (1, 2, 2.5 or 5 x 10^k) at or above `value`.
pub fn nice_top(value: f64) -> f64 {
    let step = value / 4.0;
    let magnitude = 10f64.powf(step.log10().floor());
    for factor in [1.0, 2.0, 2.5, 5.0, 10.0] {
        if factor * magnitude >= step {
            return 4.0 * factor * magnitude;
        }
    }
    value
}

const FONT: &[u8] = include_bytes!("Aileron-Regular.otf");

fn blend(mask: u32, a: u32, b: u32) -> u8 {
    let t = a * (255 - mask) + b * mask + 128;
    (((t >> 8) + t) >> 8) as u8
}

struct Font {
    face: freetype::Face,
    ascender: i64,
}

impl Font {
    fn new(lib: &freetype::Library, size: u32) -> Font {
        let face = lib.new_memory_face(FONT.to_vec(), 0).expect("embedded font");
        face.set_pixel_sizes(0, size).expect("font size");
        let ascender = face.size_metrics().map(|m| m.ascender as i64).unwrap_or(0);
        Font { face, ascender }
    }

    /// `ImageDraw.textlength`: the sum of the (hinted) advances.
    fn length(&self, s: &str) -> f64 {
        let mut pen = 0i64;
        for ch in s.chars() {
            let idx = self.face.get_char_index(ch as usize).unwrap_or(0);
            if self.face.load_glyph(idx, freetype::face::LoadFlag::DEFAULT).is_ok() {
                pen += self.face.glyph().advance().x as i64;
            }
        }
        pen as f64 / 64.0
    }
}

struct Canvas {
    im: Rgba,
    /// Scratch mask the size of the canvas: polygons are filled at their real coordinates, because the edge
    /// arithmetic is float and moving the origin changes its rounding.
    scratch: Gray,
}

/// `ROUND_UP` / `ROUND_DOWN` of Draw.c.
fn round_up(f: f64) -> i32 {
    if f >= 0.0 { (f + 0.5f32 as f64).floor() as i32 } else { -((f.abs() + 0.5f32 as f64).floor()) as i32 }
}
fn round_down(f: f64) -> i32 {
    if f >= 0.0 { (f - 0.5f32 as f64).ceil() as i32 } else { -((f.abs() - 0.5f32 as f64).ceil()) as i32 }
}

impl Canvas {
    fn put(&mut self, x: i64, y: i64, c: [u8; 3]) {
        if x >= 0 && y >= 0 && (x as usize) < self.im.w && (y as usize) < self.im.h {
            self.im.set(x as usize, y as usize, [c[0], c[1], c[2], 255]);
        }
    }

    fn rect(&mut self, c: [u8; 3]) {
        for y in 0..self.im.h {
            for x in 0..self.im.w {
                self.im.set(x, y, [c[0], c[1], c[2], 255]);
            }
        }
    }

    /// Paints `ink` where `mask` (placed at `(ox, oy)`) is set: the mask holds 0 or 255 here.
    fn paint_mask(&mut self, mask: &Gray, ox: i64, oy: i64, c: [u8; 3]) {
        for y in 0..mask.h {
            for x in 0..mask.w {
                if mask.d[y * mask.w + x] != 0 {
                    self.put(ox + x as i64, oy + y as i64, c);
                }
            }
        }
    }

    /// `ImageDraw.line` between two points with `width` > 1 (`ImagingDrawWideLine`); coordinates are cast to int.
    fn wide_line(&mut self, a: (f64, f64), b: (f64, f64), width: i32, c: [u8; 3]) {
        let (x0, y0, x1, y1) = (a.0 as i32, a.1 as i32, b.0 as i32, b.1 as i32);
        let (dx, dy) = ((x1 - x0) as f64, (y1 - y0) as f64);
        if dx == 0.0 && dy == 0.0 {
            self.put(x0 as i64, y0 as i64, c);
            return;
        }
        let big = dx.hypot(dy);
        let small = (width - 1) as f64 / 2.0;
        let (ratio_max, ratio_min) = (round_up(small) as f64 / big, round_down(small) as f64 / big);
        let dxmin = round_down(ratio_min * dy);
        let dxmax = round_down(ratio_max * dy);
        let dymin = round_down(ratio_min * dx);
        let dymax = round_down(ratio_max * dx);
        let v = [(x0 - dxmin, y0 + dymax), (x1 - dxmin, y1 + dymax), (x1 + dxmax, y1 - dymin), (x0 + dxmax, y0 - dymin)];
        let pts: Vec<(f64, f64)> = v.iter().map(|p| (p.0 as f64, p.1 as f64)).collect();
        fill_polygon(&mut self.scratch, &pts);
        let (miny, maxy) = (v.iter().map(|p| p.1).min().unwrap().max(0) as usize, (v.iter().map(|p| p.1).max().unwrap().max(0) as usize).min(self.im.h - 1));
        let w = self.im.w;
        for y in miny..=maxy {
            for x in 0..w {
                if self.scratch.d[y * w + x] != 0 {
                    self.scratch.d[y * w + x] = 0;
                    self.im.set(x, y, [c[0], c[1], c[2], 255]);
                }
            }
        }
    }

    /// `ImageDraw.ellipse(bbox, fill=c)`; the bbox is cast to int.
    fn ellipse(&mut self, bbox: (f64, f64, f64, f64), c: [u8; 3]) {
        let (x0, y0, x1, y1) = (bbox.0 as i32, bbox.1 as i32, bbox.2 as i32, bbox.3 as i32);
        if x1 < x0 || y1 < y0 {
            return;
        }
        let mut g = Gray::new((x1 - x0 + 1) as usize, (y1 - y0 + 1) as usize);
        fill_ellipse(&mut g, 0, 0, x1 - x0, y1 - y0);
        self.paint_mask(&g, x0 as i64, y0 as i64, c);
    }

    /// `ImageDraw.text((x, y), s, font=font, fill=c)` with the default `la` anchor.
    fn text(&mut self, x: f64, y: f64, s: &str, font: &Font, c: [u8; 3]) {
        use freetype::{face::LoadFlag, RenderMode};
        let (cx, cy) = (x.trunc() as i64, y.trunc() as i64);
        let (xs, ys) = (((x - x.trunc()) * 64.0).round() as i64, ((y - y.trunc()) * 64.0).round() as i64);
        let base = ((font.ascender + 63) >> 6 << 6) + ys;
        let mut mask: std::collections::HashMap<(i64, i64), u8> = Default::default();
        let mut pen = 0i64;
        for ch in s.chars() {
            let idx = font.face.get_char_index(ch as usize).unwrap_or(0);
            if font.face.load_glyph(idx, LoadFlag::DEFAULT).is_err() || font.face.glyph().render_glyph(RenderMode::Normal).is_err() {
                continue;
            }
            let g = font.face.glyph();
            let bm = g.bitmap();
            let (bw, bh, pitch) = (bm.width() as i64, bm.rows() as i64, bm.pitch() as i64);
            let buf = bm.buffer();
            let x0 = cx + ((pen + xs + 32) >> 6) + g.bitmap_left() as i64;
            let y0 = cy + ((base + 31) >> 6) - g.bitmap_top() as i64;
            for yy in 0..bh {
                for xx in 0..bw {
                    let v = buf[(yy * pitch + xx) as usize];
                    if v > 0 {
                        let e = mask.entry((x0 + xx, y0 + yy)).or_insert(0);
                        *e = (*e).max(v);
                    }
                }
            }
            pen += g.advance().x as i64;
        }
        for ((px, py), m) in mask {
            if px >= 0 && py >= 0 && (px as usize) < self.im.w && (py as usize) < self.im.h {
                let mut p = self.im.px(px as usize, py as usize);
                for i in 0..3 {
                    p[i] = blend(m as u32, p[i] as u32, c[i] as u32);
                }
                self.im.set(px as usize, py as usize, p);
            }
        }
    }
}

/// The 2x picture reduced to final size (`render_chart` minus the PNG encoding), RGBA with opaque alpha.
pub fn render_chart_image(history: &[(f64, Values)], hours: f64, highlight: &[&str], limits: &dyn Fn(&str) -> f64, end: f64) -> Rgba {
    let scale = 2.0;
    let (width, panel_h, pad) = (900.0 * scale, 170.0 * scale, 16.0 * scale);
    let (left, right, top) = (64.0 * scale, 24.0 * scale, 34.0 * scale);
    let h = (panel_h * PANELS.len() as f64 + pad) as usize;
    let mut cv = Canvas { im: Rgba::new(width as usize, h), scratch: Gray::new(width as usize, h) };
    cv.rect(SURFACE);
    let lib = freetype::Library::init().expect("freetype");
    let (title_font, label_font) = (Font::new(&lib, (15.0 * scale) as u32), Font::new(&lib, (12.0 * scale) as u32));
    let start = end - hours * 3600.0;
    let points: Vec<&(f64, Values)> = history.iter().filter(|(t, _)| *t >= start).collect();
    let sc = scale as i32;
    for (index, (key, title, unit, limit_key, _bad)) in PANELS.iter().enumerate() {
        let series: Vec<(f64, f64)> = points.iter().filter_map(|(t, v)| v.get(*key).map(|x| (*t, *x))).collect();
        let y0 = index as f64 * panel_h + pad;
        let plot = (left, y0 + top, width - right, y0 + panel_h - 30.0 * scale);
        let limit = limit_key.map(limits);
        let high = if *unit == "%" {
            100.0
        } else {
            let mut m = 1f64;
            for x in series.iter().map(|s| s.1).chain(limit.map(|l| l * 1.1)) {
                m = m.max(x);
            }
            nice_top(m)
        };
        let low = 0.0;
        let latest = series.last().map(|(_, x)| format!("  {} {unit}", super::blocks::fmt_f0(*x))).unwrap_or_default();
        cv.text(left, y0 + 4.0 * scale, title, &title_font, if highlight.contains(key) { CRITICAL } else { INK });
        cv.text(left + title_font.length(title), y0 + 4.0 * scale, &latest, &title_font, MUTED);
        let y_of = |value: f64| plot.3 - (value - low) / (high - low) * (plot.3 - plot.1);
        let x_of = |t: f64| plot.0 + (t - start) / (end - start) * (plot.2 - plot.0);
        for step in 0..5 {
            let value = low + (high - low) * step as f64 / 4.0;
            let y = y_of(value);
            cv.wide_line((plot.0, y), (plot.2, y), sc, GRID);
            let label = super::blocks::fmt_f0(value);
            cv.text(plot.0 - 8.0 * scale - label_font.length(&label), y - 7.0 * scale, &label, &label_font, MUTED);
        }
        for step in 0..=(hours as i64) {
            let t = end - step as f64 * 3600.0;
            if t < start {
                break;
            }
            let x = x_of(t);
            let label = if step == 0 { "now".to_string() } else { Utc.timestamp_opt(t as i64, 0).single().map(|d| d.format("%H:%M").to_string()).unwrap_or_default() };
            cv.text(x - label_font.length(&label) / 2.0, plot.3 + 6.0 * scale, &label, &label_font, MUTED);
        }
        if let Some(limit) = limit {
            let y = y_of(limit);
            let mut x = plot.0;
            while x < plot.2 {
                cv.wide_line((x, y), ((x + 6.0 * scale).min(plot.2), y), sc, CRITICAL);
                x += 12.0 * scale;
            }
            let tag = format!("limit {}", super::blocks::fmt_f0(limit));
            cv.text(plot.2 - label_font.length(&tag), y - 16.0 * scale, &tag, &label_font, MUTED);
        }
        let line: Vec<(f64, f64)> = series.iter().map(|(t, x)| (x_of(*t), y_of(*x))).collect();
        for w in line.windows(2) {
            cv.wide_line(w[0], w[1], 2 * sc, SERIES);
        }
        if let Some(&(x, y)) = line.last() {
            let r = 4.0 * scale;
            cv.ellipse((x - r - scale, y - r - scale, x + r + scale, y + r + scale), SURFACE);
            cv.ellipse((x - r, y - r, x + r, y + r), SERIES);
        }
    }
    resample_raw(&cv.im, (width / scale) as usize, h / 2, Filter::Lanczos)
}

/// PNG of the last `hours` of `history` (`render_chart`). `limits` maps a threshold key to its limit; `highlight`
/// panels get a red title.
pub fn render_chart(history: &[(f64, Values)], hours: f64, highlight: &[&str], limits: &dyn Fn(&str) -> f64, end: f64) -> Vec<u8> {
    let small = render_chart_image(history, hours, highlight, limits, end);
    let mut out = Vec::new();
    let enc = image::codecs::png::PngEncoder::new_with_quality(&mut out, image::codecs::png::CompressionType::Best, image::codecs::png::FilterType::Adaptive);
    use image::ImageEncoder;
    let _ = enc.write_image(&rgb_bytes(&small), small.w as u32, small.h as u32, image::ExtendedColorType::Rgb8);
    out
}
