//! Small Pillow operations: alpha_composite, paste, ImageChops, crop, transpose, point.
use super::{Gray, Rgba};

#[inline]
fn shift_div255(a: u32) -> u32 {
    ((a >> 8) + a) >> 8
}

/// `Image.alpha_composite(dst, src)` of two equal-size images (AlphaComposite.c).
fn composite_px(dst: [u8; 4], src: [u8; 4]) -> [u8; 4] {
    const PB: u32 = 7;
    if src[3] == 0 {
        return dst;
    }
    let sa = src[3] as u32;
    let da = dst[3] as u32;
    let blend = da * (255 - sa);
    let outa255 = sa * 255 + blend;
    let coef1 = sa * 255 * 255 * (1 << PB) / outa255;
    let coef2 = 255 * (1 << PB) - coef1;
    let mut out = [0u8; 4];
    for c in 0..3 {
        let t = src[c] as u32 * coef1 + dst[c] as u32 * coef2;
        out[c] = (shift_div255(t + (0x80 << PB)) >> PB) as u8;
    }
    out[3] = shift_div255(outa255 + 0x80) as u8;
    out
}

/// `dst.alpha_composite(src, (dx, dy))`; the overlay may hang over the edges.
pub fn alpha_composite(dst: &mut Rgba, src: &Rgba, dx: i64, dy: i64) {
    for sy in 0..src.h as i64 {
        let y = sy + dy;
        if y < 0 || y >= dst.h as i64 {
            continue;
        }
        for sx in 0..src.w as i64 {
            let x = sx + dx;
            if x < 0 || x >= dst.w as i64 {
                continue;
            }
            let d = dst.px(x as usize, y as usize);
            let s = src.px(sx as usize, sy as usize);
            dst.set(x as usize, y as usize, composite_px(d, s));
        }
    }
}

pub fn crop(im: &Rgba, x0: usize, y0: usize, x1: usize, y1: usize) -> Rgba {
    let (w, h) = (x1 - x0, y1 - y0);
    let mut o = Rgba::new(w, h);
    for y in 0..h {
        let s = ((y0 + y) * im.w + x0) * 4;
        o.d[y * w * 4..(y + 1) * w * 4].copy_from_slice(&im.d[s..s + w * 4]);
    }
    o
}

/// `Image.transpose` with the three rotations render.py uses. `quarter_cw` is clockwise quarter turns (1..3).
pub fn rotate_cw(im: &Rgba, quarter_cw: u8) -> Rgba {
    match quarter_cw % 4 {
        0 => im.clone(),
        2 => {
            let mut o = Rgba::new(im.w, im.h);
            for y in 0..im.h {
                for x in 0..im.w {
                    o.set(im.w - 1 - x, im.h - 1 - y, im.px(x, y));
                }
            }
            o
        }
        1 => {
            // ROTATE_270 (PIL counter-clockwise 270 == clockwise 90): (x, y) -> (h-1-y, x)
            let mut o = Rgba::new(im.h, im.w);
            for y in 0..im.h {
                for x in 0..im.w {
                    o.set(im.h - 1 - y, x, im.px(x, y));
                }
            }
            o
        }
        _ => {
            // ROTATE_90 (counter-clockwise): (x, y) -> (y, w-1-x)
            let mut o = Rgba::new(im.h, im.w);
            for y in 0..im.h {
                for x in 0..im.w {
                    o.set(y, im.w - 1 - x, im.px(x, y));
                }
            }
            o
        }
    }
}

/// `Image.rotate(-degrees, BICUBIC, expand=True)`: turned `degrees` clockwise about the centre on a canvas just big
/// enough for every corner, transparent outside the picture.
pub fn rotate_any_cw(im: &Rgba, degrees: f64) -> Rgba {
    let (sin, cos) = degrees.to_radians().sin_cos();
    let (w, h) = (im.w as f64, im.h as f64);
    let corners = [(-w / 2.0, -h / 2.0), (w / 2.0, -h / 2.0), (w / 2.0, h / 2.0), (-w / 2.0, h / 2.0)];
    let span = |v: [f64; 4]| {
        let (lo, hi) = v.iter().fold((f64::MAX, f64::MIN), |(a, b), &x| (a.min(x), b.max(x)));
        ((hi - 1e-9).ceil() - (lo + 1e-9).floor()).max(1.0) as usize
    };
    let nw = span(corners.map(|(x, y)| x * cos - y * sin));
    let nh = span(corners.map(|(x, y)| x * sin + y * cos));
    let cubic = |t: f64| {
        let t = t.abs();
        if t < 1.0 { (1.5 * t - 2.5) * t * t + 1.0 } else if t < 2.0 { ((-0.5 * t + 2.5) * t - 4.0) * t + 2.0 } else { 0.0 }
    };
    let mut o = Rgba::new(nw, nh);
    for y in 0..nh {
        for x in 0..nw {
            let dx = x as f64 + 0.5 - nw as f64 / 2.0;
            let dy = y as f64 + 0.5 - nh as f64 / 2.0;
            let sx = cos * dx + sin * dy + w / 2.0 - 0.5;
            let sy = -sin * dx + cos * dy + h / 2.0 - 0.5;
            if sx < -1.0 || sy < -1.0 || sx > w || sy > h {
                continue;
            }
            let (fx, fy) = (sx.floor() as i64, sy.floor() as i64);
            let mut acc = [0f64; 4];
            for yy in fy - 1..=fy + 2 {
                if yy < 0 || yy >= im.h as i64 {
                    continue;
                }
                let wy = cubic(sy - yy as f64);
                for xx in fx - 1..=fx + 2 {
                    if xx < 0 || xx >= im.w as i64 {
                        continue;
                    }
                    let p = im.px(xx as usize, yy as usize);
                    let a = p[3] as f64 * wy * cubic(sx - xx as f64);
                    acc[0] += p[0] as f64 * a;
                    acc[1] += p[1] as f64 * a;
                    acc[2] += p[2] as f64 * a;
                    acc[3] += a;
                }
            }
            if acc[3] <= 0.0 {
                continue;
            }
            let c = |v: f64| v.round().clamp(0.0, 255.0) as u8;
            o.set(x, y, [c(acc[0] / acc[3]), c(acc[1] / acc[3]), c(acc[2] / acc[3]), c(acc[3])]);
        }
    }
    o
}

pub fn alpha_channel(im: &Rgba) -> Gray {
    Gray { w: im.w, h: im.h, d: im.d.chunks_exact(4).map(|p| p[3]).collect() }
}

pub fn put_alpha(im: &mut Rgba, a: &Gray) {
    for (p, v) in im.d.chunks_exact_mut(4).zip(&a.d) {
        p[3] = *v;
    }
}

/// `ImageChops.multiply`: `a * b / 255` with C integer truncation.
pub fn multiply(a: &Gray, b: &Gray) -> Gray {
    Gray { w: a.w, h: a.h, d: a.d.iter().zip(&b.d).map(|(x, y)| ((*x as u32 * *y as u32) / 255) as u8).collect() }
}

/// `ImageChops.subtract(a, b)` (scale 1, offset 0), clipped.
pub fn subtract(a: &Gray, b: &Gray) -> Gray {
    Gray { w: a.w, h: a.h, d: a.d.iter().zip(&b.d).map(|(x, y)| (*x as i32 - *y as i32).clamp(0, 255) as u8).collect() }
}

/// `Gray.point(lambda v: v * num // den)`.
pub fn point_scale(a: &Gray, num: u32, den: u32) -> Gray {
    Gray { w: a.w, h: a.h, d: a.d.iter().map(|v| ((*v as u32 * num) / den).min(255) as u8).collect() }
}

/// `inner.paste(src, (ox, oy))` for L images (plain copy).
pub fn paste_gray(dst: &mut Gray, src: &Gray, ox: usize, oy: usize) {
    for y in 0..src.h {
        for x in 0..src.w {
            if x + ox < dst.w && y + oy < dst.h {
                dst.d[(y + oy) * dst.w + x + ox] = src.d[y * src.w + x];
            }
        }
    }
}

#[inline]
fn blend(mask: u32, a: u32, b: u32) -> u8 {
    let t = a * (255 - mask) + b * mask + 128;
    (((t >> 8) + t) >> 8) as u8
}

/// `avatar.paste((r, g, b, a), mask=mask)` on an RGBA image (Paste.c `fill_mask_L`, alpha-channel branch).
pub fn paste_color_mask(im: &mut Rgba, ink: [u8; 4], mask: &Gray) {
    for (p, m) in im.d.chunks_exact_mut(4).zip(&mask.d) {
        let m = *m as u32;
        for i in 0..4 {
            let mut cm = m;
            if i != 3 && cm != 0 {
                // 255 - (255 - m) * (1 - (255 - out[3]) / 255), all C int arithmetic
                cm = 255 - (255 - cm) * (1 - (255 - p[3] as u32) / 255);
            }
            p[i] = blend(cm, p[i] as u32, ink[i] as u32);
        }
    }
}

/// `frame.convert("RGB")` then back with an alpha channel: just the RGB bytes of an RGBA image.
pub fn rgb_bytes(im: &Rgba) -> Vec<u8> {
    im.d.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect()
}
