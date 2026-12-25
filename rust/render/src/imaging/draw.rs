//! Ports of Pillow's `Draw.c` filled ellipse and polygon on an "L" image (value 255).
use super::Gray;

// ---------------------------------------------------------------- ellipse

struct Quarter {
    a: i32,
    b: i32,
    cx: i32,
    cy: i32,
    ex: i32,
    ey: i32,
    a2: i64,
    b2: i64,
    a2b2: i64,
    finished: bool,
}

impl Quarter {
    fn new(a: i32, b: i32) -> Self {
        if a < 0 || b < 0 {
            return Quarter { a, b, cx: 0, cy: 0, ex: 0, ey: 0, a2: 0, b2: 0, a2b2: 0, finished: true };
        }
        let (a2, b2) = (a as i64 * a as i64, b as i64 * b as i64);
        Quarter { a, b, cx: a, cy: b % 2, ex: a % 2, ey: b, a2, b2, a2b2: a2 * b2, finished: false }
    }
    fn delta(&self, x: i64, y: i64) -> i64 {
        (self.a2 * y * y + self.b2 * x * x - self.a2b2).abs()
    }
    fn next(&mut self) -> Option<(i32, i32)> {
        if self.finished {
            return None;
        }
        let ret = (self.cx, self.cy);
        if self.cx == self.ex && self.cy == self.ey {
            self.finished = true;
        } else {
            let mut nx = self.cx;
            let mut ny = self.cy + 2;
            let mut nd = self.delta(nx as i64, ny as i64);
            if nx > 1 {
                let newd = self.delta(self.cx as i64 - 2, self.cy as i64 + 2);
                if nd > newd {
                    nx = self.cx - 2;
                    ny = self.cy + 2;
                    nd = newd;
                }
                let newd = self.delta(self.cx as i64 - 2, self.cy as i64);
                if nd > newd {
                    nx = self.cx - 2;
                    ny = self.cy;
                }
            }
            self.cx = nx;
            self.cy = ny;
        }
        let _ = (self.a, self.b);
        Some(ret)
    }
}

struct EllipseState {
    st_o: Quarter,
    st_i: Quarter,
    py: i32,
    pl: i32,
    pr: i32,
    buf: Vec<(i32, i32, i32)>, // (cl, cy, cr); popped from the end
    finished: bool,
    leftmost: i32,
}

impl EllipseState {
    fn new(a: i32, b: i32, w: i32) -> Self {
        let mut st_o = Quarter::new(a, b);
        let leftmost = a % 2;
        let mut s = EllipseState {
            st_i: Quarter::new(-1, -1),
            py: 0,
            pl: 0,
            pr: 0,
            buf: Vec::new(),
            finished: true,
            leftmost,
            st_o: Quarter::new(-1, -1),
        };
        let first = if w < 1 { None } else { st_o.next() };
        match first {
            None => {}
            Some((x, y)) => {
                s.pr = x;
                s.py = y;
                s.finished = false;
                s.st_i = Quarter::new(a - 2 * (w - 1), b - 2 * (w - 1));
                s.pl = leftmost;
            }
        }
        s.st_o = st_o;
        s
    }

    fn next(&mut self) -> Option<(i32, i32, i32)> {
        if self.buf.is_empty() {
            if self.finished {
                return None;
            }
            let y = self.py;
            let mut l = self.pl;
            let r = self.pr;
            let (mut cx, mut cy) = (0, 0);
            let mut got;
            loop {
                got = self.st_o.next();
                match got {
                    Some((x, yy)) => {
                        cx = x;
                        cy = yy;
                        if cy > y {
                            break;
                        }
                    }
                    None => break,
                }
            }
            if got.is_none() {
                self.finished = true;
            } else {
                self.pr = cx;
                self.py = cy;
            }
            loop {
                got = self.st_i.next();
                match got {
                    Some((x, yy)) => {
                        cx = x;
                        cy = yy;
                        if cy > y {
                            break;
                        }
                        l = cx;
                    }
                    None => break,
                }
            }
            self.pl = if got.is_none() { self.leftmost } else { cx };
            let _ = cy;
            // The C code pushes in this order and pops from the end.
            let mut b = Vec::new();
            if (l > 0 || l < r) && y > 0 {
                b.push((if l == 0 { 2 } else { l }, y, r));
            }
            if y > 0 {
                b.push((-r, y, -l));
            }
            if l > 0 || l < r {
                b.push((if l == 0 { 2 } else { l }, -y, r));
            }
            b.push((-r, -y, -l));
            self.buf = b;
        }
        self.buf.pop()
    }
}

/// `ImageDraw.ellipse((x0, y0, x1, y1), fill=255)` on an L image.
pub fn fill_ellipse(im: &mut Gray, x0: i32, y0: i32, x1: i32, y1: i32) {
    let a = x1 - x0;
    let b = y1 - y0;
    if a < 0 || b < 0 {
        return;
    }
    let mut st = EllipseState::new(a, b, a + b);
    while let Some((cl, cy, cr)) = st.next() {
        hline(im, x0 + (cl + a) / 2, y0 + (cy + b) / 2, x0 + (cr + a) / 2, 255);
    }
}

fn hline(im: &mut Gray, mut x0: i32, y: i32, mut x1: i32, ink: u8) {
    if y < 0 || y >= im.h as i32 {
        return;
    }
    if x0 < 0 {
        x0 = 0;
    } else if x0 >= im.w as i32 {
        return;
    }
    if x1 >= im.w as i32 {
        x1 = im.w as i32 - 1;
    }
    if x0 <= x1 {
        let row = y as usize * im.w;
        for x in x0..=x1 {
            im.d[row + x as usize] = ink;
        }
    }
}

// ---------------------------------------------------------------- polygon

#[derive(Clone, Copy, Default)]
struct Edge {
    x0: i32,
    y0: i32,
    xmin: i32,
    ymin: i32,
    xmax: i32,
    ymax: i32,
    dx: f32,
}

fn add_edge(x0: i32, y0: i32, x1: i32, y1: i32) -> Edge {
    let mut e = Edge::default();
    if x0 <= x1 {
        e.xmin = x0;
        e.xmax = x1;
    } else {
        e.xmin = x1;
        e.xmax = x0;
    }
    if y0 <= y1 {
        e.ymin = y0;
        e.ymax = y1;
    } else {
        e.ymin = y1;
        e.ymax = y0;
    }
    if y0 == y1 {
        e.dx = 0.0;
    } else {
        e.dx = (x1 - x0) as f32 / (y1 - y0) as f32;
    }
    e.x0 = x0;
    e.y0 = y0;
    e
}

fn round_up(f: f32) -> i32 {
    let f = f as f64;
    if f >= 0.0 {
        (f + 0.5f32 as f64).floor() as i32
    } else {
        -((f.abs() + 0.5f32 as f64).floor()) as i32
    }
}

fn round_down(f: f32) -> i32 {
    let f = f as f64;
    if f >= 0.0 {
        (f - 0.5f32 as f64).ceil() as i32
    } else {
        -((f.abs() - 0.5f32 as f64).ceil()) as i32
    }
}

/// `ImageDraw.polygon(points, fill=255)`: Pillow truncates every coordinate to int, builds edges and scan-fills.
pub fn fill_polygon(im: &mut Gray, pts: &[(f64, f64)]) {
    let xy: Vec<i32> = pts.iter().flat_map(|&(x, y)| [x as i32, y as i32]).collect();
    let count = pts.len();
    if count == 0 {
        return;
    }
    let mut e: Vec<Edge> = Vec::new();
    let mut i = 0;
    while i + 1 < count {
        let (x0, y0, x1, y1) = (xy[i * 2], xy[i * 2 + 1], xy[i * 2 + 2], xy[i * 2 + 3]);
        if y0 == y1 && i != 0 && y0 == xy[i * 2 - 1] {
            let last = e.len() - 1;
            if x1 > x0 && x0 > xy[i * 2 - 2] {
                e[last].xmax = x1;
                i += 1;
                continue;
            } else if x1 < x0 && x0 < xy[i * 2 - 2] {
                e[last].xmin = x1;
                i += 1;
                continue;
            }
        }
        e.push(add_edge(x0, y0, x1, y1));
        i += 1;
    }
    if xy[i * 2] != xy[0] || xy[i * 2 + 1] != xy[1] {
        e.push(add_edge(xy[i * 2], xy[i * 2 + 1], xy[0], xy[1]));
    }
    polygon_generic(im, &e);
}

fn polygon_generic(im: &mut Gray, e: &[Edge]) {
    let n = e.len();
    let mut edge_table: Vec<&Edge> = Vec::new();
    let mut ymin = im.h as i32 - 1;
    let mut ymax = 0;
    for ed in e.iter().take(n) {
        if ymin > ed.ymin {
            ymin = ed.ymin;
        }
        if ymax < ed.ymax {
            ymax = ed.ymax;
        }
        if ed.ymin == ed.ymax {
            hline(im, ed.xmin, ed.ymin, ed.xmax, 255);
            continue;
        }
        edge_table.push(ed);
    }
    if ymin < 0 {
        ymin = 0;
    }
    if ymax > im.h as i32 {
        ymax = im.h as i32;
    }
    let ec = edge_table.len();
    let mut xx = vec![0f32; ec * 2];
    while ymin <= ymax {
        let mut j = 0usize;
        for i in 0..ec {
            let cur = edge_table[i];
            if ymin >= cur.ymin && ymin <= cur.ymax {
                xx[j] = (ymin - cur.y0) as f32 * cur.dx + cur.x0 as f32;
                j += 1;
                if ymin == cur.ymax && ymin < ymax {
                    xx[j] = xx[j - 1];
                    j += 1;
                } else if (ymin == cur.ymin || ymin == cur.ymax) && cur.dx != 0.0 {
                    for k in 0..i {
                        let other = edge_table[k];
                        if (ymin != other.ymin && ymin != other.ymax) || other.dx == 0.0 {
                            continue;
                        }
                        let ox = (ymin - other.y0) as f32 * other.dx + other.x0 as f32;
                        if xx[j - 1].round() == ox.round() {
                            let offset = if ymin == cur.ymax { -1 } else { 1 };
                            let adj = (ymin + offset - cur.y0) as f32 * cur.dx + cur.x0 as f32;
                            if ymin + offset >= other.ymin && ymin + offset <= other.ymax {
                                let adj_other = (ymin + offset - other.y0) as f32 * other.dx + other.x0 as f32;
                                if xx[j - 1] > adj + 1.0 && xx[j - 1] > adj_other + 1.0 {
                                    xx[j - 1] = adj.max(adj_other).round() + 1.0;
                                } else if xx[j - 1] < adj - 1.0 && xx[j - 1] < adj_other - 1.0 {
                                    xx[j - 1] = adj.min(adj_other).round() - 1.0;
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }
        xx[..j].sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mut i = 1;
        while i < j {
            hline(im, round_up(xx[i - 1]), ymin, round_down(xx[i]), 255);
            i += 2;
        }
        ymin += 1;
    }
}
