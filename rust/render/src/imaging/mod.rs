//! Pillow-compatible image primitives (ports of libImaging routines), used by `check_emoji`.
//!
//! Every function here mirrors the Pillow 12 C code it is named after so the output is bit-exact
//! (checked by the parity harness in `rust/parity/`).
pub mod draw;
pub mod gif;
pub mod ops;
pub mod quant;
pub mod resample;

/// 8-bit RGBA image, row-major, straight (non-premultiplied) alpha unless noted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub w: usize,
    pub h: usize,
    pub d: Vec<u8>,
}

impl Rgba {
    pub fn new(w: usize, h: usize) -> Self {
        Rgba { w, h, d: vec![0; w * h * 4] }
    }
    pub fn from_raw(w: usize, h: usize, d: Vec<u8>) -> Self {
        assert_eq!(d.len(), w * h * 4);
        Rgba { w, h, d }
    }
    #[inline]
    pub fn px(&self, x: usize, y: usize) -> [u8; 4] {
        let i = (y * self.w + x) * 4;
        [self.d[i], self.d[i + 1], self.d[i + 2], self.d[i + 3]]
    }
    #[inline]
    pub fn set(&mut self, x: usize, y: usize, p: [u8; 4]) {
        let i = (y * self.w + x) * 4;
        self.d[i..i + 4].copy_from_slice(&p);
    }
}

/// 8-bit single channel ("L") image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gray {
    pub w: usize,
    pub h: usize,
    pub d: Vec<u8>,
}

impl Gray {
    pub fn new(w: usize, h: usize) -> Self {
        Gray { w, h, d: vec![0; w * h] }
    }
}

/// Python's `round()` on a float: ties go to the even integer.
pub fn py_round(x: f64) -> i64 {
    x.round_ties_even() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_round_is_banker() {
        assert_eq!(py_round(0.5), 0);
        assert_eq!(py_round(1.5), 2);
        assert_eq!(py_round(2.5), 2);
        assert_eq!(py_round(-0.5), 0);
        assert_eq!(py_round(63.999), 64);
    }

    #[test]
    fn resize_same_size_is_copy_and_alpha_is_premultiplied() {
        let mut im = Rgba::new(4, 4);
        for p in im.d.chunks_exact_mut(4) {
            p.copy_from_slice(&[200, 100, 50, 255]);
        }
        assert_eq!(resample::resize(&im, 4, 4, resample::Filter::Lanczos), im);
        // a transparent colour must not bleed into the opaque neighbours (premultiplied resampling)
        im.set(0, 0, [0, 255, 0, 0]);
        let out = resample::resize(&im, 2, 2, resample::Filter::Lanczos);
        for p in out.d.chunks_exact(4) {
            if p[3] == 255 {
                // Lanczos overshoots a little, but the transparent pixel's green (255) must not leak in
                assert!(p[1] < 120, "{p:?}");
            }
        }
    }

    #[test]
    fn alpha_composite_rules() {
        let mut dst = Rgba::new(1, 1);
        dst.set(0, 0, [10, 20, 30, 255]);
        let mut src = Rgba::new(1, 1);
        ops::alpha_composite(&mut dst, &src, 0, 0); // src alpha 0: untouched
        assert_eq!(dst.px(0, 0), [10, 20, 30, 255]);
        src.set(0, 0, [200, 200, 200, 255]);
        ops::alpha_composite(&mut dst, &src, 0, 0);
        assert_eq!(dst.px(0, 0), [200, 200, 200, 255]);
    }

    #[test]
    fn rotations_are_clockwise() {
        let mut im = Rgba::new(2, 1);
        im.set(0, 0, [1, 0, 0, 255]);
        im.set(1, 0, [2, 0, 0, 255]);
        let r = ops::rotate_cw(&im, 1); // a 2x1 row turned clockwise is a column, left pixel on top
        assert_eq!((r.w, r.h), (1, 2));
        assert_eq!(r.px(0, 0)[0], 1);
        assert_eq!(r.px(0, 1)[0], 2);
        assert_eq!(ops::rotate_cw(&ops::rotate_cw(&im, 1), 1), ops::rotate_cw(&im, 2));
        assert_eq!(ops::rotate_cw(&ops::rotate_cw(&im, 2), 1), ops::rotate_cw(&im, 3));
    }

    #[test]
    fn any_angle_turns_clockwise_on_a_bigger_transparent_canvas() {
        let mut im = Rgba::new(41, 41);
        for y in 0..41 {
            for x in 0..41 {
                im.set(x, y, [0, 0, 255, 255]);
            }
        }
        let r = ops::rotate_any_cw(&im, 45.0);
        assert!(r.w > 41 && r.h > 41);
        assert_eq!(r.px(0, 0)[3], 0);
        assert_eq!(r.px(r.w / 2, r.h / 2), [0, 0, 255, 255]);
        let mut dot = Rgba::new(41, 41);
        dot.set(35, 20, [255, 0, 0, 255]); // right of centre; clockwise 45 puts it below-right
        let t = ops::rotate_any_cw(&dot, 45.0);
        let (mut best, mut at) = (0, (0, 0));
        for y in 0..t.h {
            for x in 0..t.w {
                if t.px(x, y)[3] > best {
                    best = t.px(x, y)[3];
                    at = (x, y);
                }
            }
        }
        assert!(at.0 > t.w / 2 && at.1 > t.h / 2, "{at:?} in {}x{}", t.w, t.h);
    }

    #[test]
    fn circle_mask_is_symmetric_and_round() {
        let mut g = Gray::new(64, 64);
        draw::fill_ellipse(&mut g, 0, 0, 63, 63);
        assert_eq!(g.d[32 * 64 + 32], 255);
        assert_eq!(g.d[0], 0);
        for y in 0..64 {
            for x in 0..64 {
                assert_eq!(g.d[y * 64 + x], g.d[y * 64 + 63 - x]);
                assert_eq!(g.d[y * 64 + x], g.d[(63 - y) * 64 + x]);
            }
        }
    }

    #[test]
    fn quantize_keeps_few_colors_exact_and_caps_the_palette() {
        let px: Vec<[u8; 3]> = (0..100).map(|i| [[200, 10, 10], [10, 200, 10], [10, 10, 200]][i % 3]).collect();
        let q = quant::quantize(&px, 6);
        assert_eq!(q.palette.len(), 9);
        for (i, p) in px.iter().enumerate() {
            let e = q.indices[i] as usize * 3;
            assert_eq!(&q.palette[e..e + 3], p);
        }
        let many: Vec<[u8; 3]> = (0..4096).map(|i| [(i % 256) as u8, (i / 16 % 256) as u8, (i * 7 % 256) as u8]).collect();
        assert!(quant::quantize(&many, 32).palette.len() <= 96);
    }

    #[test]
    fn identical_gif_frames_merge_and_keep_total_delay() {
        let f = gif::PFrame { w: 20, h: 20, idx: vec![1; 400], pal: vec![0, 0, 0, 255, 0, 0] };
        let mut g = f.clone();
        g.idx[5] = 0;
        let (_, dec) = gif::encode_full(&[f.clone(), f.clone(), g.clone(), g], &[50, 50, 50, 50], None);
        assert_eq!(dec.len(), 2);
        assert_eq!(dec[0].1, 100);
        assert_eq!(dec[1].1, 100);
    }
}
