//! Port of Pillow's `libImaging/Resample.c` (8 bits per channel, 4 bands) plus the RGBA premultiply
//! wrapper `Image.resize` adds around it.
use super::Rgba;
use std::f64::consts::PI;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    Bilinear,
    Bicubic,
    Lanczos,
}

fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        return 1.0;
    }
    let x = x * PI;
    x.sin() / x
}

fn filter(f: Filter, mut x: f64) -> f64 {
    match f {
        Filter::Bilinear => {
            if x < 0.0 {
                x = -x;
            }
            if x < 1.0 { 1.0 - x } else { 0.0 }
        }
        Filter::Bicubic => {
            const A: f64 = -0.5;
            if x < 0.0 {
                x = -x;
            }
            if x < 1.0 {
                return ((A + 2.0) * x - (A + 3.0)) * x * x + 1.0;
            }
            if x < 2.0 {
                return (((x - 5.0) * x + 8.0) * x - 4.0) * A;
            }
            0.0
        }
        Filter::Lanczos => {
            if (-3.0..3.0).contains(&x) {
                sinc(x) * sinc(x / 3.0)
            } else {
                0.0
            }
        }
    }
}

fn support(f: Filter) -> f64 {
    match f {
        Filter::Bilinear => 1.0,
        Filter::Bicubic => 2.0,
        Filter::Lanczos => 3.0,
    }
}

const PRECISION_BITS: i32 = 32 - 8 - 2;

struct Coeffs {
    ksize: usize,
    bounds: Vec<(i32, i32)>, // (xmin, xmax count)
    kk: Vec<i32>,            // normalised fixed point
}

fn precompute(in_size: usize, in0: f32, in1: f32, out_size: usize, f: Filter) -> Coeffs {
    let mut filterscale = (in1 - in0) as f64 / out_size as f64;
    let scale = filterscale;
    if filterscale < 1.0 {
        filterscale = 1.0;
    }
    let sup = support(f) * filterscale;
    let ksize = (sup.ceil() as usize) * 2 + 1;
    let mut kk = vec![0f64; out_size * ksize];
    let mut bounds = Vec::with_capacity(out_size);
    let inv = 1.0 / filterscale;
    for xx in 0..out_size {
        let center = in0 as f64 + (xx as f64 + 0.5) * scale;
        let mut ww = 0.0;
        let mut xmin = (center - sup + 0.5) as i32;
        if xmin < 0 {
            xmin = 0;
        }
        let mut xmax = (center + sup + 0.5) as i32;
        if xmax > in_size as i32 {
            xmax = in_size as i32;
        }
        xmax -= xmin;
        let k = &mut kk[xx * ksize..(xx + 1) * ksize];
        for x in 0..xmax.max(0) as usize {
            let w = filter(f, (x as f64 + xmin as f64 - center + 0.5) * inv);
            k[x] = w;
            ww += w;
        }
        if ww != 0.0 {
            for v in k.iter_mut().take(xmax.max(0) as usize) {
                *v /= ww;
            }
        }
        bounds.push((xmin, xmax));
    }
    let norm: Vec<i32> = kk
        .iter()
        .map(|&p| {
            if p < 0.0 {
                (-0.5 + p * (1i64 << PRECISION_BITS) as f64) as i32
            } else {
                (0.5 + p * (1i64 << PRECISION_BITS) as f64) as i32
            }
        })
        .collect();
    Coeffs { ksize, bounds, kk: norm }
}

#[inline]
fn clip8(v: i32) -> u8 {
    (v >> PRECISION_BITS).clamp(0, 255) as u8
}

/// Resample without any alpha handling (the C routine). Output is `w` x `h`.
pub fn resample_raw(src: &Rgba, w: usize, h: usize, f: Filter) -> Rgba {
    let need_h = w != src.w;
    let need_v = h != src.h;
    let v = precompute(src.h, 0.0, src.h as f32, h, f);
    let ybox_first = v.bounds[0].0;
    let ybox_last = v.bounds[h - 1].0 + v.bounds[h - 1].1;
    let mut vb = v.bounds.clone();
    let tmp: Rgba;
    let mut cur: &Rgba = src;
    if need_h {
        let hc = precompute(src.w, 0.0, src.w as f32, w, f);
        for b in vb.iter_mut() {
            b.0 -= ybox_first;
        }
        let rows = (ybox_last - ybox_first).max(0) as usize;
        let mut out = Rgba::new(w, rows);
        for yy in 0..rows {
            let line = &src.d[(yy + ybox_first as usize) * src.w * 4..(yy + ybox_first as usize + 1) * src.w * 4];
            for xx in 0..w {
                let (xmin, xmax) = hc.bounds[xx];
                let k = &hc.kk[xx * hc.ksize..];
                let mut ss = [1i32 << (PRECISION_BITS - 1); 4];
                for x in 0..xmax as usize {
                    let p = (x + xmin as usize) * 4;
                    for c in 0..4 {
                        ss[c] = ss[c].wrapping_add((line[p + c] as i32).wrapping_mul(k[x]));
                    }
                }
                let o = (yy * w + xx) * 4;
                for c in 0..4 {
                    out.d[o + c] = clip8(ss[c]);
                }
            }
        }
        tmp = out;
        cur = &tmp;
    }
    if need_v {
        let mut out = Rgba::new(cur.w, h);
        for yy in 0..h {
            let (ymin, ymax) = vb[yy];
            let k = &v.kk[yy * v.ksize..];
            for xx in 0..cur.w {
                let mut ss = [1i32 << (PRECISION_BITS - 1); 4];
                for y in 0..ymax as usize {
                    let p = ((y + ymin as usize) * cur.w + xx) * 4;
                    for c in 0..4 {
                        ss[c] = ss[c].wrapping_add((cur.d[p + c] as i32).wrapping_mul(k[y]));
                    }
                }
                let o = (yy * cur.w + xx) * 4;
                for c in 0..4 {
                    out.d[o + c] = clip8(ss[c]);
                }
            }
        }
        return out;
    }
    cur.clone()
}

#[inline]
fn muldiv255(a: u32, b: u32) -> u32 {
    let t = a * b + 128;
    ((t >> 8) + t) >> 8
}

/// RGBA -> RGBa (premultiply), Convert.c `rgbA2rgba`.
pub fn premultiply(im: &Rgba) -> Rgba {
    let mut out = im.clone();
    premultiply_in_place(&mut out);
    out
}

pub(crate) fn premultiply_in_place(im: &mut Rgba) {
    for p in im.d.chunks_exact_mut(4) {
        let a = p[3] as u32;
        for c in 0..3 {
            p[c] = muldiv255(p[c] as u32, a) as u8;
        }
    }
}

/// RGBa -> RGBA (un-premultiply), Convert.c `rgba2rgbA`.
pub fn unpremultiply(im: &Rgba) -> Rgba {
    let mut out = im.clone();
    unpremultiply_in_place(&mut out);
    out
}

pub(crate) fn unpremultiply_in_place(im: &mut Rgba) {
    for p in im.d.chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a != 255 && a != 0 {
            for c in 0..3 {
                p[c] = ((255 * p[c] as u32) / a).min(255) as u8;
            }
        }
    }
}

/// `Image.resize((w, h), filter)` for an RGBA image.
pub fn resize(im: &Rgba, w: usize, h: usize, f: Filter) -> Rgba {
    if im.w == w && im.h == h {
        return im.clone();
    }
    let mut out = resample_raw(&premultiply(im), w, h, f);
    unpremultiply_in_place(&mut out);
    out
}
