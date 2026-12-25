//! Port of Pillow's median-cut quantizer (`Quant.c`, `QuantHash.c`, `QuantHeap.c`), i.e. what
//! `Image.quantize(colors=N, dither=NONE)` does for an RGB image (method MEDIANCUT, no k-means).
//!
//! The hash table is simulated exactly (bucket count growth, sorted buckets, comparison by hash value) because
//! its iteration order decides how ties are broken in the median cut.
use std::collections::HashMap;

type Px = [u8; 3];

#[inline]
fn phash(p: Px, scale: u32) -> u32 {
    let (r, g, b) = ((p[0] >> scale) as u32, (p[1] >> scale) as u32, (p[2] >> scale) as u32);
    r.wrapping_mul(463) ^ (g << 8).wrapping_mul(10069) ^ (b << 16).wrapping_mul(64997)
}

struct Node {
    key: Px,
    hash: u32,
    value: u32,
}

struct Table {
    buckets: Vec<Vec<Node>>,
    count: u32,
    scale: u32,
}

fn find_prime(mut start: i64, dir: i64) -> i64 {
    const UNIT: [u8; 16] = [0, 1, 0, 1, 0, 0, 0, 1, 0, 1, 0, 1, 0, 1, 0, 0];
    while start > 1 {
        if UNIT[(start & 0x0f) as usize] == 0 {
            start += dir;
            continue;
        }
        // the C loop `if (!start % t)` can never break, so the first candidate that passes `unit` is returned
        break;
    }
    start
}

impl Table {
    fn new() -> Self {
        Table { buckets: (0..11).map(|_| Vec::new()).collect(), count: 0, scale: 0 }
    }

    fn insert_sorted(&mut self, node: Node, combine: bool) {
        let len = self.buckets.len() as u32;
        let b = &mut self.buckets[(node.hash % len) as usize];
        let pos = b.partition_point(|n| n.hash < node.hash);
        if pos < b.len() && b[pos].hash == node.hash {
            if combine {
                b[pos].key = node.key;
                b[pos].value += node.value;
            } else {
                b[pos].key = node.key;
                b[pos].value = node.value;
            }
            return;
        }
        b.insert(pos, node);
        self.count += 1;
    }

    fn rehash(&mut self, new_size: usize, combine: bool) {
        let old = std::mem::replace(&mut self.buckets, (0..new_size).map(|_| Vec::new()).collect());
        self.count = 0;
        let scale = self.scale;
        for b in old {
            for mut n in b {
                n.hash = phash(n.key, scale);
                self.insert_sorted(n, combine);
            }
        }
    }

    fn resize(&mut self) {
        let old = self.buckets.len() as u32;
        let mut new = old as i64;
        if self.count * 3 < old {
            new = find_prime(old as i64 / 2 - 1, -1);
        } else if old * 3 < self.count {
            new = find_prime(old as i64 * 2 + 1, 1);
        }
        if new < 11 {
            new = old as i64;
        }
        if new != old as i64 {
            self.rehash(new as usize, false);
        }
    }

    /// `hashtable_insert_or_update_computed` with new=1 / exists=+1.
    fn bump(&mut self, key: Px) {
        let h = phash(key, self.scale);
        let len = self.buckets.len() as u32;
        let b = &mut self.buckets[(h % len) as usize];
        let pos = b.partition_point(|n| n.hash < h);
        if pos < b.len() && b[pos].hash == h {
            b[pos].value += 1;
            return;
        }
        b.insert(pos, Node { key, hash: h, value: 1 });
        self.count += 1;
        self.resize();
    }

    fn lookup_mut(&mut self, key: Px) -> Option<&mut Node> {
        let h = phash(key, self.scale);
        let len = self.buckets.len() as u32;
        let b = &mut self.buckets[(h % len) as usize];
        let pos = b.partition_point(|n| n.hash < h);
        if pos < b.len() && b[pos].hash == h {
            Some(&mut b[pos])
        } else {
            None
        }
    }

    fn lookup(&self, key: Px) -> Option<u32> {
        let h = phash(key, self.scale);
        let b = &self.buckets[(h % self.buckets.len() as u32) as usize];
        let pos = b.partition_point(|n| n.hash < h);
        (pos < b.len() && b[pos].hash == h).then(|| b[pos].value)
    }
}

struct PNode {
    p: Px,
    count: i32,
}

struct BoxNode {
    lists: [Vec<usize>; 3],
    volume: i32,
    pixel_count: u32,
    l: Option<usize>,
    r: Option<usize>,
}

fn mergesort(list: Vec<usize>, nodes: &[PNode], axis: usize) -> Vec<usize> {
    if list.len() <= 1 {
        return list;
    }
    let mid = (list.len() + 1) / 2;
    let a = mergesort(list[..mid].to_vec(), nodes, axis);
    let b = mergesort(list[mid..].to_vec(), nodes, axis);
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if nodes[a[i]].p[axis] > nodes[b[j]].p[axis] {
            out.push(a[i]);
            i += 1;
        } else {
            out.push(b[j]);
            j += 1;
        }
    }
    out.extend_from_slice(&a[i..]);
    out.extend_from_slice(&b[j..]);
    out
}

fn volume(boxes: &mut [BoxNode], id: usize, nodes: &[PNode]) -> i32 {
    if boxes[id].volume >= 0 {
        return boxes[id].volume;
    }
    let b = &boxes[id];
    let v = if b.lists[0].is_empty() {
        0
    } else {
        let rh = nodes[b.lists[0][0]].p[0] as i32;
        let rl = nodes[*b.lists[0].last().unwrap()].p[0] as i32;
        let gh = nodes[b.lists[1][0]].p[1] as i32;
        let gl = nodes[*b.lists[1].last().unwrap()].p[1] as i32;
        let bh = nodes[b.lists[2][0]].p[2] as i32;
        let bl = nodes[*b.lists[2].last().unwrap()].p[2] as i32;
        (rh - rl + 1) * (gh - gl + 1) * (bh - bl + 1)
    };
    boxes[id].volume = v;
    v
}

struct Heap {
    h: Vec<usize>, // 1-based
    count: usize,
}

impl Heap {
    fn new() -> Self {
        Heap { h: vec![0; 256], count: 0 }
    }
    fn cmp(boxes: &[BoxNode], a: usize, b: usize) -> i32 {
        boxes[a].pixel_count as i32 - boxes[b].pixel_count as i32
    }
    fn add(&mut self, boxes: &[BoxNode], val: usize) {
        if self.count == self.h.len() - 1 {
            let n = self.h.len() * 2;
            self.h.resize(n, 0);
        }
        self.count += 1;
        let mut k = self.count;
        while k != 1 {
            if Self::cmp(boxes, val, self.h[k / 2]) <= 0 {
                break;
            }
            self.h[k] = self.h[k / 2];
            k >>= 1;
        }
        self.h[k] = val;
    }
    fn remove(&mut self, boxes: &[BoxNode]) -> Option<usize> {
        if self.count == 0 {
            return None;
        }
        let r = self.h[1];
        let v = self.h[self.count];
        self.count -= 1;
        let mut k = 1;
        while k * 2 <= self.count {
            let mut l = k * 2;
            if l < self.count && Self::cmp(boxes, self.h[l], self.h[l + 1]) < 0 {
                l += 1;
            }
            if Self::cmp(boxes, v, self.h[l]) > 0 {
                break;
            }
            self.h[k] = self.h[l];
            k = l;
        }
        self.h[k] = v;
        Some(r)
    }
}

/// Returns the (left, right) split of a box's three sorted lists along the heaviest axis.
fn split(boxes: &mut Vec<BoxNode>, id: usize, nodes: &[PNode]) {
    let (f0, f1, f2) = {
        let b = &boxes[id];
        let rh = nodes[b.lists[0][0]].p[0] as i32;
        let rl = nodes[*b.lists[0].last().unwrap()].p[0] as i32;
        let gh = nodes[b.lists[1][0]].p[1] as i32;
        let gl = nodes[*b.lists[1].last().unwrap()].p[1] as i32;
        let bh = nodes[b.lists[2][0]].p[2] as i32;
        let bl = nodes[*b.lists[2].last().unwrap()].p[2] as i32;
        ((rh - rl) * 77, (gh - gl) * 150, (bh - bl) * 29)
    };
    let f = [f0, f1, f2];
    let mut best = f[0];
    let mut axis = 0;
    for i in 1..3 {
        if best < f[i] {
            best = f[i];
            axis = i;
        }
    }
    let pixel_count = boxes[id].pixel_count;
    let lists = std::mem::take(&mut boxes[id].lists);
    // splitlists
    let mut flag: HashMap<usize, bool> = HashMap::new();
    let axl = &lists[axis];
    let mut n_count = [0u32; 2];
    let mut left = 0u32;
    let mut ci = 0usize;
    while ci < axl.len() {
        let c = axl[ci];
        left += nodes[c].count as u32;
        n_count[0] += nodes[c].count as u32;
        flag.insert(c, false);
        ci += 1;
        if left * 2 > pixel_count {
            break;
        }
    }
    let mut n_right = 0;
    if ci < axl.len() {
        let split_val = nodes[axl[ci - 1]].p[axis];
        while ci < axl.len() {
            let c = axl[ci];
            if split_val != nodes[c].p[axis] {
                break;
            }
            flag.insert(c, false);
            n_count[0] += nodes[c].count as u32;
            ci += 1;
        }
    }
    while ci < axl.len() {
        let c = axl[ci];
        flag.insert(c, true);
        n_right += 1;
        n_count[1] += nodes[c].count as u32;
        ci += 1;
    }
    if n_right == 0 {
        let tail_val = nodes[*axl.last().unwrap()].p[axis];
        for &c in axl.iter().rev() {
            if tail_val != nodes[c].p[axis] {
                break;
            }
            flag.insert(c, true);
            n_count[0] -= nodes[c].count as u32;
            n_count[1] += nodes[c].count as u32;
        }
    }
    let mut left_lists: [Vec<usize>; 3] = Default::default();
    let mut right_lists: [Vec<usize>; 3] = Default::default();
    for i in 0..3 {
        for &c in &lists[i] {
            if flag[&c] {
                right_lists[i].push(c);
            } else {
                left_lists[i].push(c);
            }
        }
    }
    let l = boxes.len();
    boxes.push(BoxNode { lists: left_lists, volume: -1, pixel_count: n_count[0], l: None, r: None });
    boxes.push(BoxNode { lists: right_lists, volume: -1, pixel_count: n_count[1], l: None, r: None });
    boxes[id].l = Some(l);
    boxes[id].r = Some(l + 1);
}

fn dist_sq(a: Px, b: Px) -> u32 {
    let d = |x: u8, y: u8| {
        let v = x as i32 - y as i32;
        (v * v) as u32
    };
    d(a[0], b[0]) + d(a[1], b[1]) + d(a[2], b[2])
}

pub struct Quantized {
    /// Palette entry per pixel.
    pub indices: Vec<u8>,
    /// RGB palette, 3 bytes per entry (`Image.getpalette()` of the result: no more than `colors` entries).
    pub palette: Vec<u8>,
}

/// `Image.fromarray(rgb, "RGB").quantize(colors=colors, dither=Image.Dither.NONE)`.
fn quantize_slow(pixels: &[Px], colors: usize) -> Quantized {
    let n = pixels.len();
    let mut h = Table::new();
    for &p in pixels {
        h.bump(p);
        while h.count > 65536 {
            h.scale += 1;
            let len = h.buckets.len();
            h.rehash(len, true);
        }
    }
    // hash_to_list: iterate the table, prepend each node to every list
    let mut nodes: Vec<PNode> = Vec::new();
    for b in &h.buckets {
        for nd in b {
            nodes.push(PNode { p: [nd.key[0] >> h.scale, nd.key[1] >> h.scale, nd.key[2] >> h.scale], count: nd.value as i32 });
        }
    }
    let base: Vec<usize> = (0..nodes.len()).rev().collect();
    let mut lists: [Vec<usize>; 3] = Default::default();
    for i in 0..3 {
        lists[i] = mergesort(base.clone(), &nodes, i);
    }
    let mut boxes = vec![BoxNode { lists, volume: -1, pixel_count: n as u32, l: None, r: None }];
    let mut heap = Heap::new();
    heap.add(&boxes, 0);
    let mut np = colors;
    'outer: while {
        np -= 1;
        np != 0
    } {
        let node = loop {
            match heap.remove(&boxes) {
                None => break 'outer,
                Some(id) => {
                    if volume(&mut boxes, id, &nodes) != 1 {
                        break id;
                    }
                }
            }
        };
        if boxes[node].lists[0].is_empty() {
            break;
        }
        split(&mut boxes, node, &nodes);
        let (l, r) = (boxes[node].l.unwrap(), boxes[node].r.unwrap());
        heap.add(&boxes, l);
        heap.add(&boxes, r);
    }
    // annotate_hash_table: leaves left to right
    let mut entries = 0u32;
    let mut stack = vec![0usize];
    while let Some(id) = stack.pop() {
        if let (Some(l), Some(r)) = (boxes[id].l, boxes[id].r) {
            stack.push(r);
            stack.push(l);
            continue;
        }
        for &ni in &boxes[id].lists[0] {
            let q = [nodes[ni].p[0] << h.scale, nodes[ni].p[1] << h.scale, nodes[ni].p[2] << h.scale];
            if let Some(node) = h.lookup_mut(q) {
                node.value = entries;
            }
        }
        if !boxes[id].lists[0].is_empty() {
            entries += 1;
        }
    }
    let ne = entries as usize;
    // palette from the boxes
    let mut avg = vec![[0u32; 3]; ne];
    let mut cnt = vec![0u32; ne];
    let pe: Vec<usize> = pixels.iter().map(|&p| h.lookup(p).expect("pixel in table") as usize).collect();
    for (&p, &e) in pixels.iter().zip(&pe) {
        for c in 0..3 {
            avg[e][c] += p[c] as u32;
        }
        cnt[e] += 1;
    }
    let pal: Vec<Px> = (0..ne)
        .map(|i| {
            let f = |s: u32| (0.5 + s as f64 / cnt[i] as f64) as u8;
            [f(avg[i][0]), f(avg[i][1]), f(avg[i][2])]
        })
        .collect();
    // distance tables
    let mut dist = vec![0u32; ne * ne];
    for i in 0..ne {
        for j in 0..i {
            let d = dist_sq(pal[i], pal[j]);
            dist[i * ne + j] = d;
            dist[j * ne + i] = d;
        }
    }
    let order: Vec<Vec<usize>> = (0..ne)
        .map(|i| {
            let mut v: Vec<usize> = (0..ne).collect();
            v.sort_by(|&a, &b| dist[i * ne + a].cmp(&dist[i * ne + b]).then(a.cmp(&b)));
            v
        })
        .collect();
    let mut cache: HashMap<u32, usize> = HashMap::new();
    let mut indices = Vec::with_capacity(n);
    for (i, &p) in pixels.iter().enumerate() {
        let key = u32::from_le_bytes([p[0], p[1], p[2], 0]);
        if let Some(&m) = cache.get(&key) {
            indices.push(m as u8);
            continue;
        }
        let start = pe[i];
        let mut bestdist = dist_sq(pal[start], p);
        let mut bestmatch = start;
        let initial = bestdist << 2;
        for &idx in &order[start] {
            if dist[start * ne + idx] <= initial {
                let d = dist_sq(pal[idx], p);
                if d < bestdist {
                    bestdist = d;
                    bestmatch = idx;
                }
            } else {
                break;
            }
        }
        cache.insert(key, bestmatch);
        indices.push(bestmatch as u8);
    }
    Quantized { indices, palette: pal.iter().flatten().copied().collect() }
}


// ---------------------------------------------------------------------------------------------------------------
// Fast path: identical output to `quantize_slow`, built from the distinct colours instead of per-pixel table work.

struct Open {
    keys: Vec<u64>,
    vals: Vec<u32>,
    shift: u32,
}

impl Open {
    fn new(max_items: usize) -> Self {
        let cap = (max_items.max(8) * 2).next_power_of_two();
        Open { keys: vec![u64::MAX; cap], vals: vec![0; cap], shift: 32 - cap.trailing_zeros() }
    }
    /// Returns (value, inserted); `new_val` is stored when the key is new.
    #[inline]
    fn get_or_insert(&mut self, key: u64, new_val: u32) -> (u32, bool) {
        let mask = self.keys.len() - 1;
        let mut i = ((key as u32).wrapping_mul(0x9E37_79B1) >> self.shift) as usize;
        loop {
            let k = self.keys[i];
            if k == key {
                return (self.vals[i], false);
            }
            if k == u64::MAX {
                self.keys[i] = key;
                self.vals[i] = new_val;
                return (new_val, true);
            }
            i = (i + 1) & mask;
        }
    }
}

fn next_size(old: u32, count: u32) -> u32 {
    let mut new = old as i64;
    if count * 3 < old {
        new = find_prime(old as i64 / 2 - 1, -1);
    } else if old * 3 < count {
        new = find_prime(old as i64 * 2 + 1, 1);
    }
    if new < 11 {
        new = old as i64;
    }
    new as u32
}

fn split_fast(boxes: &mut Vec<BoxNode>, id: usize, nodes: &[PNode], flag: &mut [bool]) {
    let b = &boxes[id];
    let ext = |a: usize| nodes[b.lists[a][0]].p[a] as i32 - nodes[*b.lists[a].last().unwrap()].p[a] as i32;
    let f = [ext(0) * 77, ext(1) * 150, ext(2) * 29];
    let mut best = f[0];
    let mut axis = 0;
    for i in 1..3 {
        if best < f[i] {
            best = f[i];
            axis = i;
        }
    }
    let pixel_count = boxes[id].pixel_count;
    let lists = std::mem::take(&mut boxes[id].lists);
    let axl = &lists[axis];
    let mut n_count = [0u32; 2];
    let mut left = 0u32;
    let mut ci = 0usize;
    while ci < axl.len() {
        let c = axl[ci];
        left += nodes[c].count as u32;
        n_count[0] += nodes[c].count as u32;
        flag[c] = false;
        ci += 1;
        if left * 2 > pixel_count {
            break;
        }
    }
    let mut n_right = 0;
    if ci < axl.len() {
        let split_val = nodes[axl[ci - 1]].p[axis];
        while ci < axl.len() {
            let c = axl[ci];
            if split_val != nodes[c].p[axis] {
                break;
            }
            flag[c] = false;
            n_count[0] += nodes[c].count as u32;
            ci += 1;
        }
    }
    while ci < axl.len() {
        let c = axl[ci];
        flag[c] = true;
        n_right += 1;
        n_count[1] += nodes[c].count as u32;
        ci += 1;
    }
    if n_right == 0 {
        let tail_val = nodes[*axl.last().unwrap()].p[axis];
        for &c in axl.iter().rev() {
            if tail_val != nodes[c].p[axis] {
                break;
            }
            flag[c] = true;
            n_count[0] -= nodes[c].count as u32;
            n_count[1] += nodes[c].count as u32;
        }
    }
    // all three lists hold the same nodes, so the sizes come from the axis list
    let n_flagged = axl.iter().filter(|&&c| flag[c]).count();
    let (nl, nr) = (axl.len() - n_flagged, n_flagged);
    let mut left_lists: [Vec<usize>; 3] = Default::default();
    let mut right_lists: [Vec<usize>; 3] = Default::default();
    for i in 0..3 {
        // branch-free partition: write to both, advance one (one spare slot absorbs the discarded write)
        let mut lv = vec![0usize; nl + 1];
        let mut rv = vec![0usize; nr + 1];
        let (mut li, mut ri) = (0usize, 0usize);
        for &c in &lists[i] {
            let f = flag[c] as usize;
            lv[li] = c;
            rv[ri] = c;
            li += 1 - f;
            ri += f;
        }
        lv.truncate(nl);
        rv.truncate(nr);
        left_lists[i] = lv;
        right_lists[i] = rv;
    }
    let l = boxes.len();
    boxes.push(BoxNode { lists: left_lists, volume: -1, pixel_count: n_count[0], l: None, r: None });
    boxes.push(BoxNode { lists: right_lists, volume: -1, pixel_count: n_count[1], l: None, r: None });
    boxes[id].l = Some(l);
    boxes[id].r = Some(l + 1);
}

/// `Image.fromarray(rgb, "RGB").quantize(colors=colors, dither=Image.Dither.NONE)`.
pub fn quantize(pixels: &[Px], colors: usize) -> Quantized {
    quantize_fast(pixels, colors).unwrap_or_else(|| quantize_slow(pixels, colors))
}

fn quantize_fast(pixels: &[Px], colors: usize) -> Option<Quantized> {
    let n = pixels.len();
    if n == 0 || colors < 2 {
        return None;
    }
    // distinct colours in first-seen order
    let mut ct = Open::new(n);
    let mut cols: Vec<Px> = Vec::new();
    let mut ccount: Vec<u32> = Vec::new();
    let mut cid: Vec<u32> = Vec::with_capacity(n);
    for &p in pixels {
        let key = u32::from_le_bytes([p[0], p[1], p[2], 0]) as u64;
        let (i, ins) = ct.get_or_insert(key, cols.len() as u32);
        if ins {
            cols.push(p);
            ccount.push(0);
        }
        ccount[i as usize] += 1;
        cid.push(i);
    }
    // hash nodes: first-seen key per hash, count summed (scale 0)
    let mut ht = Open::new(cols.len());
    struct N {
        key: Px,
        hash: u32,
        count: u32,
    }
    let mut raw: Vec<N> = Vec::new();
    let mut color_node: Vec<u32> = Vec::with_capacity(cols.len());
    for (ci, &p) in cols.iter().enumerate() {
        let h = phash(p, 0);
        let (ni, ins) = ht.get_or_insert(h as u64, raw.len() as u32);
        if ins {
            raw.push(N { key: p, hash: h, count: 0 });
        }
        raw[ni as usize].count += ccount[ci];
        color_node.push(ni);
    }
    let d = raw.len();
    if d > 65536 {
        return None;
    }
    let mut m = 11u32;
    for c in 1..=d as u32 {
        m = next_size(m, c);
    }
    let mut ord: Vec<u32> = (0..d as u32).collect();
    ord.sort_unstable_by_key(|&i| (((raw[i as usize].hash % m) as u64) << 32) | raw[i as usize].hash as u64);
    let mut rank = vec![0u32; d];
    let nodes: Vec<PNode> = ord
        .iter()
        .enumerate()
        .map(|(k, &i)| {
            rank[i as usize] = k as u32;
            PNode { p: raw[i as usize].key, count: raw[i as usize].count as i32 }
        })
        .collect();
    for v in color_node.iter_mut() {
        *v = rank[*v as usize];
    }
    // Pillow's mergesort over the reversed list leaves equal keys in ascending node order: a counting sort
    // by key descending (stable over ascending node ids) gives the same permutation.
    let mut lists: [Vec<usize>; 3] = Default::default();
    for a in 0..3 {
        let mut start = [0usize; 257];
        for x in &nodes {
            start[255 - x.p[a] as usize + 1] += 1;
        }
        for k in 0..256 {
            start[k + 1] += start[k];
        }
        let mut out = vec![0usize; d];
        for (i, x) in nodes.iter().enumerate() {
            let slot = &mut start[255 - x.p[a] as usize];
            out[*slot] = i;
            *slot += 1;
        }
        lists[a] = out;
    }
    let mut boxes = vec![BoxNode { lists, volume: -1, pixel_count: n as u32, l: None, r: None }];
    let mut heap = Heap::new();
    heap.add(&boxes, 0);
    let mut flag = vec![false; d];
    let mut np = colors;
    'outer: while {
        np -= 1;
        np != 0
    } {
        let node = loop {
            match heap.remove(&boxes) {
                None => break 'outer,
                Some(id) => {
                    if volume(&mut boxes, id, &nodes) != 1 {
                        break id;
                    }
                }
            }
        };
        if boxes[node].lists[0].is_empty() {
            break;
        }
        split_fast(&mut boxes, node, &nodes, &mut flag);
        let (l, r) = (boxes[node].l.unwrap(), boxes[node].r.unwrap());
        heap.add(&boxes, l);
        heap.add(&boxes, r);
    }
    let mut entry = vec![0u32; d];
    let mut entries = 0u32;
    let mut stack = vec![0usize];
    while let Some(id) = stack.pop() {
        if let (Some(l), Some(r)) = (boxes[id].l, boxes[id].r) {
            stack.push(r);
            stack.push(l);
            continue;
        }
        for &ni in &boxes[id].lists[0] {
            entry[ni] = entries;
        }
        if !boxes[id].lists[0].is_empty() {
            entries += 1;
        }
    }
    let ne = entries as usize;
    let mut avg = vec![[0u32; 3]; ne];
    let mut cnt = vec![0u32; ne];
    for (ci, p) in cols.iter().enumerate() {
        let e = entry[color_node[ci] as usize] as usize;
        for c in 0..3 {
            avg[e][c] += p[c] as u32 * ccount[ci];
        }
        cnt[e] += ccount[ci];
    }
    let pal: Vec<Px> = (0..ne)
        .map(|i| {
            let f = |s: u32| (0.5 + s as f64 / cnt[i] as f64) as u8;
            [f(avg[i][0]), f(avg[i][1]), f(avg[i][2])]
        })
        .collect();
    let mut dist = vec![0u32; ne * ne];
    for i in 0..ne {
        for j in 0..i {
            let dd = dist_sq(pal[i], pal[j]);
            dist[i * ne + j] = dd;
            dist[j * ne + i] = dd;
        }
    }
    // A colour only looks at palette entries within 4x its distance to its own entry, so sort just those.
    let starts: Vec<usize> = (0..cols.len()).map(|ci| entry[color_node[ci] as usize] as usize).collect();
    let mut reach = vec![0u32; ne];
    for (ci, &p) in cols.iter().enumerate() {
        let s = starts[ci];
        reach[s] = reach[s].max(dist_sq(pal[s], p) << 2);
    }
    let order: Vec<Vec<u32>> = (0..ne)
        .map(|i| {
            let mut v: Vec<u32> = (0..ne as u32).filter(|&a| dist[i * ne + a as usize] <= reach[i]).collect();
            v.sort_unstable_by_key(|&a| ((dist[i * ne + a as usize] as u64) << 32) | a as u64);
            v
        })
        .collect();
    let best: Vec<u8> = cols
        .iter()
        .enumerate()
        .map(|(ci, &p)| {
            let start = starts[ci];
            let mut bestdist = dist_sq(pal[start], p);
            let mut bestmatch = start;
            let initial = bestdist << 2;
            for &idx in &order[start] {
                let idx = idx as usize;
                if dist[start * ne + idx] <= initial {
                    let dd = dist_sq(pal[idx], p);
                    if dd < bestdist {
                        bestdist = dd;
                        bestmatch = idx;
                    }
                } else {
                    break;
                }
            }
            bestmatch as u8
        })
        .collect();
    let indices: Vec<u8> = cid.iter().map(|&c| best[c as usize]).collect();
    Some(Quantized { indices, palette: pal.iter().flatten().copied().collect() })
}

#[cfg(test)]
mod fast_tests {
    use super::*;

    fn rng(seed: &mut u64) -> u32 {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (*seed >> 33) as u32
    }

    #[test]
    fn fast_matches_slow() {
        let mut s = 7u64;
        for (n, levels, colors) in [(1usize, 256u32, 256usize), (50, 4, 16), (3000, 256, 256), (16384, 256, 256), (16384, 8, 64), (16384, 40, 255), (5000, 3, 256), (70000, 256, 256), (20000, 256, 2)] {
            let px: Vec<Px> = (0..n)
                .map(|_| {
                    let q = |s: &mut u64| (rng(s) % levels * (255 / levels.max(1).min(255))) as u8;
                    [q(&mut s), q(&mut s), q(&mut s)]
                })
                .collect();
            let a = quantize_fast(&px, colors);
            let b = quantize_slow(&px, colors);
            if let Some(a) = a {
                assert_eq!(a.palette, b.palette, "palette n={n}");
                assert_eq!(a.indices, b.indices, "indices n={n}");
            }
        }
    }
}
