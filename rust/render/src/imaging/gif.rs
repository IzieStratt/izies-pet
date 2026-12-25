//! GIF writer that reproduces Pillow's `GifImagePlugin` output byte for byte for the way check-emoji saves
//! (`save_all=True, loop=0, disposal=2, transparency=N, optimize=True, duration=[...]`): palette
//! optimisation, identical-frame merging, bbox cropping against the transparent background, and the
//! `GifEncode.c` LZW coder (interlaced when a single frame is written).

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PFrame {
    pub w: usize,
    pub h: usize,
    pub idx: Vec<u8>,
    /// RGB bytes, as `Image.getpalette()` returns them (any length).
    pub pal: Vec<u8>,
}

fn pal_rgb(pal: &[u8], i: u8) -> [u8; 3] {
    let o = i as usize * 3;
    if o + 3 <= pal.len() {
        [pal[o], pal[o + 1], pal[o + 2]]
    } else {
        [0, 0, 0] // entries past the palette convert to black
    }
}

fn bit_length(n: usize) -> u32 {
    usize::BITS - n.leading_zeros()
}

/// `_get_optimize` + `remap_palette`; also remaps/clears the transparency index like `_normalize_palette`.
fn normalize_palette(f: &PFrame, transparency: &mut Option<u8>) -> PFrame {
    if f.w == 0 || f.h == 0 || f.w * f.h >= 512 * 512 {
        return f.clone();
    }
    let mut hist = [0usize; 256];
    for &i in &f.idx {
        hist[i as usize] += 1;
    }
    let used: Vec<usize> = (0..256).filter(|&i| hist[i] > 0).collect();
    if used.is_empty() {
        return f.clone();
    }
    let mut remap = *used.last().unwrap() >= used.len();
    if !remap {
        let num = f.pal.len() / 3;
        let size = if num == 0 { 2 } else { 1usize << bit_length(num - 1) };
        remap = used.len() <= size / 2 && size > 2;
    }
    if !remap {
        return f.clone();
    }
    let mut pal = Vec::new();
    let mut new_pos = [0u8; 256];
    for (i, &old) in used.iter().enumerate() {
        let s = old * 3;
        if s < f.pal.len() {
            pal.extend_from_slice(&f.pal[s..(s + 3).min(f.pal.len())]);
        }
        new_pos[old] = i as u8;
    }
    let idx = f.idx.iter().map(|&i| new_pos[i as usize]).collect();
    if let Some(t) = *transparency {
        *transparency = used.iter().position(|&u| u == t as usize).map(|p| p as u8);
    }
    PFrame { w: f.w, h: f.h, idx, pal }
}

fn get_bbox(base: &PFrame, frame: &PFrame) -> Option<(usize, usize, usize, usize)> {
    let same_pal = base.pal == frame.pal;
    let (mut x0, mut y0, mut x1, mut y1) = (usize::MAX, usize::MAX, 0usize, 0usize);
    for y in 0..frame.h {
        for x in 0..frame.w {
            let i = y * frame.w + x;
            let differs = if same_pal {
                base.idx[i] != frame.idx[i]
            } else {
                pal_rgb(&base.pal, base.idx[i]) != pal_rgb(&frame.pal, frame.idx[i])
            };
            if differs {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x + 1);
                y1 = y1.max(y + 1);
            }
        }
    }
    (x0 != usize::MAX).then_some((x0, y0, x1, y1))
}

fn color_table_size(pal_len: usize) -> u8 {
    if pal_len == 0 {
        0
    } else if pal_len < 9 {
        1
    } else {
        (bit_length(pal_len / 3 - 1) - 1) as u8
    }
}

fn header_palette(pal: &[u8]) -> Vec<u8> {
    let size = color_table_size(pal.len());
    let mut p = pal.to_vec();
    let diff = (2usize << size) as isize - (pal.len() / 3) as isize;
    if diff > 0 {
        p.extend(std::iter::repeat(0).take(diff as usize * 3));
    }
    p
}

/// Open-addressing (prefix << 8 | byte) -> code map, at most 4096 live entries in 8192 slots.
struct CodeTable {
    keys: Vec<u32>,
    vals: Vec<u16>,
}

impl CodeTable {
    const SLOTS: usize = 8192;
    fn new() -> Self {
        CodeTable { keys: vec![u32::MAX; Self::SLOTS], vals: vec![0; Self::SLOTS] }
    }
    #[inline]
    fn slot(key: u32) -> usize {
        (key.wrapping_mul(0x9E37_79B1) >> 19) as usize
    }
    #[inline]
    fn get(&self, key: u32) -> Option<u32> {
        let mut i = Self::slot(key);
        loop {
            let k = self.keys[i];
            if k == key {
                return Some(self.vals[i] as u32);
            }
            if k == u32::MAX {
                return None;
            }
            i = (i + 1) & (Self::SLOTS - 1);
        }
    }
    #[inline]
    fn insert(&mut self, key: u32, val: u32) {
        let mut i = Self::slot(key);
        while self.keys[i] != u32::MAX && self.keys[i] != key {
            i = (i + 1) & (Self::SLOTS - 1);
        }
        self.keys[i] = key;
        self.vals[i] = val as u16;
    }
    fn clear(&mut self) {
        self.keys.fill(u32::MAX);
    }
}

fn lzw(data: &[u8]) -> Vec<u8> {
    // GifEncode.c with bits = 8
    let clear = 256u32;
    let end = 257u32;
    let mut out_bits: Vec<u8> = Vec::new();
    let (mut buf, mut buf_left) = (0u32, 8u32);
    let mut put = |code: u32, width: u32, out: &mut Vec<u8>| {
        let (mut code, mut left) = (code, width);
        while left > 0 {
            if buf_left == 0 {
                out.push(buf as u8);
                buf = 0;
                buf_left = 8;
            }
            let n = buf_left.min(left);
            buf |= (code & ((1 << n) - 1)) << (8 - buf_left);
            code >>= n;
            buf_left -= n;
            left -= n;
        }
    };
    let mut next_code = end + 1;
    let mut max_code = 2 * clear - 1;
    let mut width = 9u32;
    let mut table = CodeTable::new();
    put(clear, width, &mut out_bits);
    let mut it = data.iter();
    if let Some(&first) = it.next() {
        let mut head = first as u32;
        for &tail in it {
            let tail = tail as u32;
            let key = (head << 8) | tail;
            if let Some(c) = table.get(key) {
                head = c;
                continue;
            }
            put(head, width, &mut out_bits);
            if next_code < 4096 {
                table.insert(key, next_code);
                if next_code > max_code {
                    max_code = max_code * 2 + 1;
                    width += 1;
                }
                next_code += 1;
            } else {
                put(clear, width, &mut out_bits);
                next_code = end + 1;
                max_code = 2 * clear - 1;
                width = 9;
                table.clear();
            }
            head = tail;
        }
        put(head, width, &mut out_bits);
    }
    put(end, width, &mut out_bits);
    if buf_left < 8 {
        out_bits.push(buf as u8);
    }
    // sub-blocks of at most 255 bytes
    let mut out = Vec::new();
    for chunk in out_bits.chunks(255) {
        out.push(chunk.len() as u8);
        out.extend_from_slice(chunk);
    }
    out
}

fn row_order(h: usize, interlace: bool) -> Vec<usize> {
    if !interlace {
        return (0..h).collect();
    }
    let mut rows = Vec::with_capacity(h);
    for (start, step) in [(0, 8), (4, 8), (2, 4), (1, 2)] {
        let mut y = start;
        while y < h {
            rows.push(y);
            y += step;
        }
    }
    rows
}

fn frame_data(f: &PFrame, interlace: bool) -> Vec<u8> {
    let mut px = Vec::with_capacity(f.idx.len());
    for y in row_order(f.h, interlace) {
        px.extend_from_slice(&f.idx[y * f.w..(y + 1) * f.w]);
    }
    let mut out = vec![8u8];
    out.extend(lzw(&px));
    out.push(0);
    out
}

fn crop(f: &PFrame, b: (usize, usize, usize, usize)) -> PFrame {
    let (w, h) = (b.2 - b.0, b.3 - b.1);
    let mut idx = Vec::with_capacity(w * h);
    for y in b.1..b.3 {
        idx.extend_from_slice(&f.idx[y * f.w + b.0..y * f.w + b.2]);
    }
    PFrame { w, h, idx, pal: f.pal.clone() }
}

fn o16(v: usize) -> [u8; 2] {
    (v as u16).to_le_bytes()
}

fn global_header(f: &PFrame, out: &mut Vec<u8>) {
    // loop is always given (0) so the version is 89a
    out.extend_from_slice(b"GIF89a");
    out.extend_from_slice(&o16(f.w));
    out.extend_from_slice(&o16(f.h));
    out.push(color_table_size(f.pal.len()) + 128);
    out.push(0);
    out.push(0);
    out.extend(header_palette(&f.pal));
    out.extend_from_slice(b"!\xff\x0bNETSCAPE2.0\x03\x01\x00\x00\x00");
}

fn local_header(out: &mut Vec<u8>, duration_ms: u32, transparency: Option<u8>, f: &PFrame, offset: (usize, usize), flags: u8, with_table: bool) {
    let duration = (duration_ms / 10) as usize;
    let disposal = 2u8;
    let packed = (transparency.is_some() as u8) | (disposal << 2);
    out.extend_from_slice(b"!\xf9\x04");
    out.push(packed);
    out.extend_from_slice(&o16(duration));
    out.push(transparency.unwrap_or(0));
    out.push(0);
    let mut flags = flags;
    let mut table = Vec::new();
    if with_table {
        let size = color_table_size(f.pal.len());
        if size != 0 {
            flags |= 128 | size;
            table = header_palette(&f.pal);
        }
    }
    out.push(b',');
    out.extend_from_slice(&o16(offset.0));
    out.extend_from_slice(&o16(offset.1));
    out.extend_from_slice(&o16(f.w));
    out.extend_from_slice(&o16(f.h));
    out.push(flags);
    out.extend(table);
}

struct Kept {
    frame: PFrame,
    bbox: Option<(usize, usize, usize, usize)>,
    duration: u32,
    transparency: Option<u8>,
}

/// `frames[0].save(out, "GIF", save_all=True, append_images=frames[1:], duration=durations, loop=0, disposal=2,
/// transparency=transparency, optimize=True)`.
pub fn encode(frames: &[PFrame], durations: &[u32], transparency: Option<u8>) -> Vec<u8> {
    encode_full(frames, durations, transparency).0
}

/// What a reader of the written file sees: one full-canvas RGBA picture per frame actually written (identical
/// neighbours were merged) with its delay in ms (Pillow stores centiseconds, so 10 ms steps).
pub fn encode_full(frames: &[PFrame], durations: &[u32], transparency: Option<u8>) -> (Vec<u8>, Vec<(super::Rgba, u32)>) {
    let mut kept: Vec<Kept> = Vec::new();
    let mut previous: Option<PFrame> = None;
    let mut background: Option<PFrame> = None;
    let orig_transparency = transparency;
    for (n, f) in frames.iter().enumerate() {
        let mut tr = transparency;
        let nf = normalize_palette(f, &mut tr);
        let duration = durations[n];
        let bbox;
        if !kept.is_empty() {
            let prev = previous.as_ref().unwrap();
            match get_bbox(prev, &nf) {
                None => {
                    if duration != 0 {
                        kept.last_mut().unwrap().duration += duration;
                    }
                    continue;
                }
                Some(b) => {
                    // the previous kept frame always has disposal 2 here
                    match orig_transparency {
                        Some(color) => {
                            if background.is_none() {
                                background = Some(PFrame { w: nf.w, h: nf.h, idx: vec![color; nf.w * nf.h], pal: kept[0].frame.pal.clone() });
                            }
                            bbox = get_bbox(background.as_ref().unwrap(), &nf);
                        }
                        None => bbox = Some((0, 0, nf.w, nf.h)),
                    }
                    let _ = b;
                }
            }
        } else {
            bbox = None;
        }
        previous = Some(nf.clone());
        kept.push(Kept { frame: nf, bbox, duration, transparency: tr });
    }
    let decoded: Vec<(super::Rgba, u32)> = kept
        .iter()
        .map(|k| {
            let b = k.bbox.unwrap_or((0, 0, k.frame.w, k.frame.h));
            let mut canvas = super::Rgba::new(k.frame.w, k.frame.h);
            for y in b.1..b.3 {
                for x in b.0..b.2 {
                    let i = k.frame.idx[y * k.frame.w + x];
                    if Some(i) != k.transparency {
                        let c = pal_rgb(&k.frame.pal, i);
                        canvas.set(x, y, [c[0], c[1], c[2], 255]);
                    }
                }
            }
            (canvas, k.duration / 10 * 10)
        })
        .collect();
    let mut out = Vec::new();
    if kept.len() == 1 {
        // _write_single_frame: interlaced, global palette
        let k = &kept[0];
        global_header(&k.frame, &mut out);
        let interlace = k.frame.w.min(k.frame.h) >= 16;
        local_header(&mut out, k.duration, k.transparency, &k.frame, (0, 0), if interlace { 64 } else { 0 }, false);
        out.extend(frame_data(&k.frame, interlace));
        out.push(b';');
        return (out, decoded);
    }
    for k in &kept {
        let (f, offset, with_table) = match k.bbox {
            None => {
                global_header(&k.frame, &mut out);
                (k.frame.clone(), (0, 0), false)
            }
            Some(b) => {
                let cropped = if b != (0, 0, k.frame.w, k.frame.h) { crop(&k.frame, b) } else { k.frame.clone() };
                (cropped, (b.0, b.1), true)
            }
        };
        local_header(&mut out, k.duration, k.transparency, &f, offset, 0, with_table);
        out.extend(frame_data(&f, false));
    }
    out.push(b';');
    (out, decoded)
}
