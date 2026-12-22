//! Real-pixel images for terminals that can show them.
//!
//! At startup we ask the terminal what it speaks. With the Kitty protocol each
//! image is sent once and then placed; with Sixel the visible part is drawn
//! again whenever it moves. Every other terminal keeps the half-block pixels
//! that `paint` puts in the cells, which also sit under the real ones.

use std::collections::HashMap;
use std::fmt::Write as _;
#[cfg(unix)]
use std::io::Read;
use std::io::Write;
use std::time::{Duration, Instant};

use image::{RgbImage, imageops};

use crate::paint::{Grid, ImageRef, Rgb, VIDEO};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Protocol {
    Blocks,
    Sixel,
    Kitty,
}

/// Size of one terminal cell in the pixels the graphics protocol uses.
pub type CellPx = (u32, u32);

/// Largest Sixel picture side we send; xterm cuts pictures off at 1000 px.
pub const MAX_SIXEL_SIDE: u32 = 960;
/// Images scaled to more pixels than this stay as blocks.
const MAX_IMAGE_PX: u64 = 24_000_000;
/// Scaled images kept for scrolling back, in bytes (ours for Sixel, the terminal's for Kitty).
const SIXEL_CACHE: usize = 16 << 20;
const KITTY_CACHE: usize = 64 << 20;

/// One scaled picture: an image at a size, over a page colour, under a tint.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct Look {
    blob: u64,
    cols: u32,
    rows: u32,
    under: Rgb,
    tint: Rgb,
    tint_alpha: u8,
}

/// A rectangle of cells showing part of a picture.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Tile {
    look: Look,
    /// First cell of the picture shown here.
    from: (u32, u32),
    /// Where it goes on the page grid.
    at: (u16, u16),
    size: (u16, u16),
}

enum Scaled {
    Indexed(Indexed),
    /// Already in the terminal, under this id.
    Kitty { id: u32, bytes: usize },
}

impl Scaled {
    fn bytes(&self) -> usize {
        match self {
            Scaled::Indexed(i) => i.px.len(),
            Scaled::Kitty { bytes, .. } => *bytes,
        }
    }
}

pub struct Gfx {
    protocol: Protocol,
    cell: CellPx,
    shown: Vec<(Tile, u32)>,
    cache: HashMap<Look, Scaled>,
    alpha: HashMap<u64, bool>,
    /// Pictures of other parts of the program to take off the screen.
    gone: Vec<u32>,
    next_id: u32,
}

impl Gfx {
    /// Ask the terminal what it supports. Call in raw mode, before reading events.
    /// `force` skips the choice of protocol but still needs a known cell size.
    pub fn detect(force: Option<Protocol>) -> Self {
        let mut gfx = Gfx {
            protocol: Protocol::Blocks,
            cell: (0, 0),
            shown: Vec::new(),
            cache: HashMap::new(),
            alpha: HashMap::new(),
            gone: Vec::new(),
            // Ids are shared by everything running in the window, so start somewhere of our own.
            next_id: (std::process::id() & 0xffff) << 12 | 1,
        };
        if force == Some(Protocol::Blocks) {
            return gfx;
        }
        let answer = parse_answer(&ask_terminal());
        let Some(cell) = answer.cell.or_else(cell_from_window) else { return gfx };
        gfx.cell = cell;
        gfx.protocol = force.unwrap_or(match (answer.kitty, answer.sixel) {
            (true, _) => Protocol::Kitty,
            (_, true) => Protocol::Sixel,
            _ => Protocol::Blocks,
        });
        gfx
    }

    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    pub fn cell(&self) -> CellPx {
        self.cell
    }

    pub fn is_on(&self) -> bool {
        self.protocol != Protocol::Blocks
    }

    /// The window changed: everything on screen is about to be cleared, and the
    /// cell size may differ (a font zoom arrives as a resize).
    pub fn resized(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        if !self.is_on() {
            return Ok(());
        }
        self.clear(out)?;
        if let Some(cell) = cell_from_window() {
            self.cell = cell;
        }
        Ok(())
    }

    /// Take every image off the screen and forget the scaled copies.
    pub fn clear(&mut self, out: &mut impl Write) -> std::io::Result<()> {
        if self.protocol == Protocol::Kitty {
            for s in self.cache.values() {
                if let Scaled::Kitty { id, .. } = s {
                    write!(out, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\")?;
                }
            }
        }
        self.shown.clear();
        self.cache.clear();
        out.flush()
    }

    /// What to write to show the images of `grid`, whose first row is terminal row
    /// `top`. Write it after the cells: writing a cell removes the Sixel pixels in it.
    pub fn frame(&mut self, grid: Option<&Grid>, top: u16) -> String {
        let mut s = String::new();
        for id in self.gone.drain(..) {
            let _ = write!(s, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
        }
        s + &self.images(grid, top)
    }

    /// Delete Kitty pictures (the video's) with the next draw.
    pub fn forget(&mut self, ids: [u32; 2]) {
        if self.protocol == Protocol::Kitty {
            self.gone.extend(ids);
        }
    }

    fn images(&mut self, grid: Option<&Grid>, top: u16) -> String {
        let images = grid.map_or(&[][..], |g| &g.images);
        if !self.is_on() || (images.is_empty() && self.shown.is_empty()) {
            return String::new();
        }
        let tiles = grid.map(|g| self.tiles(g)).unwrap_or_default();
        let old = std::mem::take(&mut self.shown);
        let mut s = String::new();
        if self.protocol == Protocol::Kitty {
            for (t, placement) in &old {
                if !tiles.contains(t) {
                    if let Some(Scaled::Kitty { id, .. }) = self.cache.get(&t.look) {
                        let _ = write!(s, "\x1b_Ga=d,d=i,i={id},p={placement},q=2\x1b\\");
                    }
                }
            }
        }
        let (cw, ch) = self.cell;
        for t in tiles {
            // Same picture in the same cells: none of those cells were rewritten.
            if let Some(o) = old.iter().find(|(o, _)| *o == t) {
                self.shown.push(*o);
                continue;
            }
            if !self.cache.contains_key(&t.look) {
                let Some(img) = images.iter().find(|i| i.data.id() == t.look.blob) else { continue };
                let rgb = render(img, &t.look, self.cell);
                let scaled = if self.protocol == Protocol::Kitty {
                    let id = self.new_id();
                    kitty_send(&mut s, id, &rgb);
                    Scaled::Kitty { id, bytes: rgb.len() }
                } else {
                    Scaled::Indexed(Indexed::new(&rgb))
                };
                self.cache.insert(t.look, scaled);
            }
            let placement = self.new_id();
            let (x, y) = (t.from.0 * cw, t.from.1 * ch);
            let (w, h) = (t.size.0 as u32 * cw, t.size.1 as u32 * ch);
            let _ = write!(s, "\x1b[{};{}H", top + t.at.1 + 1, t.at.0 + 1);
            match &self.cache[&t.look] {
                Scaled::Indexed(img) => img.sixel(&mut s, x, y, w, h),
                Scaled::Kitty { id, .. } => {
                    let _ = write!(
                        s,
                        "\x1b_Ga=p,i={id},p={placement},x={x},y={y},w={w},h={h},c={},r={},C=1,q=2\x1b\\",
                        t.size.0, t.size.1
                    );
                }
            }
            self.shown.push((t, placement));
        }
        self.trim(&mut s);
        // Keep the cursor where the address bar wants it.
        if s.is_empty() { s } else { format!("\x1b7{s}\x1b8") }
    }

    pub fn new_id(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    /// Over the limit, drop the pictures that are not on screen.
    fn trim(&mut self, s: &mut String) {
        let limit = if self.protocol == Protocol::Kitty { KITTY_CACHE } else { SIXEL_CACHE };
        if self.cache.values().map(Scaled::bytes).sum::<usize>() <= limit {
            return;
        }
        let shown = &self.shown;
        self.cache.retain(|look, scaled| {
            let keep = shown.iter().any(|(t, _)| t.look == *look);
            if let (false, Scaled::Kitty { id, .. }) = (keep, scaled) {
                let _ = write!(s, "\x1b_Ga=d,d=I,i={id},q=2\x1b\\");
            }
            keep
        });
    }

    /// Cover the image cells of the grid with rectangles. Cells that text or a box
    /// was painted over are not image cells any more, so they stay visible.
    fn tiles(&mut self, grid: &Grid) -> Vec<Tile> {
        let (cw, ch) = self.cell;
        let looks: Vec<bool> = grid
            .images
            .iter()
            .map(|i| {
                *self
                    .alpha
                    .entry(i.data.id())
                    .or_insert_with(|| i.data.data().chunks_exact(4).any(|p| p[3] < 255))
            })
            .collect();
        let look_at = |x: u16, y: u16| -> Option<(u32, Look)> {
            let c = &grid.cells[y as usize * grid.w as usize + x as usize];
            if c.img == VIDEO {
                return None;
            }
            let n = c.img.checked_sub(1)?;
            let img = &grid.images[n as usize];
            if (img.cols * cw) as u64 * (img.rows * ch) as u64 > MAX_IMAGE_PX {
                return None;
            }
            let look = Look {
                blob: img.data.id(),
                cols: img.cols,
                rows: img.rows,
                under: if looks[n as usize] { c.under } else { Rgb::WHITE },
                tint: if c.tint.1 > 0.0 { c.tint.0 } else { Rgb::BLACK },
                tint_alpha: (c.tint.1 * 255.0).round() as u8,
            };
            Some((n, look))
        };
        let (max_w, max_h) = if self.protocol == Protocol::Sixel {
            ((MAX_SIXEL_SIDE / cw).max(1) as u16, (MAX_SIXEL_SIDE / ch).max(1) as u16)
        } else {
            (u16::MAX, u16::MAX)
        };
        let mut done = vec![false; grid.cells.len()];
        let mut out = Vec::new();
        for y in 0..grid.h {
            for x in 0..grid.w {
                let i = |x: u16, y: u16| y as usize * grid.w as usize + x as usize;
                if done[i(x, y)] {
                    continue;
                }
                let Some(want) = look_at(x, y) else { continue };
                let same = |x: u16, y: u16| !done[i(x, y)] && look_at(x, y) == Some(want);
                let mut w = 1;
                while w < max_w && x + w < grid.w && same(x + w, y) {
                    w += 1;
                }
                let mut h = 1;
                while h < max_h && y + h < grid.h && (x..x + w).all(|xx| same(xx, y + h)) {
                    h += 1;
                }
                for yy in y..y + h {
                    done[i(x, yy)..i(x, yy) + w as usize].fill(true);
                }
                let img = &grid.images[want.0 as usize];
                out.push(Tile {
                    look: want.1,
                    from: ((x as i32 - img.x) as u32, (y as i32 - img.y) as u32),
                    at: (x, y),
                    size: (w, h),
                });
            }
        }
        out
    }
}

/// Flatten an image onto its page colour, scale it to its cells and tint it.
fn render(img: &ImageRef, look: &Look, cell: CellPx) -> RgbImage {
    let mix = |under: u8, over: u8, a: u8| ((under as u32 * (255 - a as u32) + over as u32 * a as u32 + 127) / 255) as u8;
    let u = [look.under.0, look.under.1, look.under.2];
    let mut flat = Vec::with_capacity(img.width as usize * img.height as usize * 3);
    for p in img.data.data().chunks_exact(4) {
        flat.extend((0..3).map(|i| mix(u[i], p[i], p[3])));
    }
    flat.resize(img.width as usize * img.height as usize * 3, 255);
    let flat = RgbImage::from_raw(img.width, img.height, flat).expect("buffer matches size");
    let (w, h) = (look.cols * cell.0, look.rows * cell.1);
    let mut out = if (w, h) == flat.dimensions() {
        flat
    } else {
        imageops::resize(&flat, w, h, imageops::FilterType::CatmullRom)
    };
    if look.tint_alpha > 0 {
        let t = [look.tint.0, look.tint.1, look.tint.2];
        for p in out.pixels_mut() {
            for i in 0..3 {
                p.0[i] = mix(p.0[i], t[i], look.tint_alpha);
            }
        }
    }
    out
}

fn kitty_send(s: &mut String, id: u32, rgb: &RgbImage) {
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let packed = z.write_all(rgb).and_then(|_| z.finish()).expect("writing to memory");
    let (w, h) = rgb.dimensions();
    // 3072 bytes are 4096 base64 characters, the most one chunk may hold.
    let mut chunks = packed.chunks(3072).peekable();
    let mut head = format!("a=t,i={id},f=24,s={w},v={h},o=z,q=2,");
    while let Some(c) = chunks.next() {
        let more = chunks.peek().is_some() as u8;
        let _ = write!(s, "\x1b_G{head}m={more};");
        base64(s, c);
        s.push_str("\x1b\\");
        head = "q=2,".into();
    }
}

fn base64(s: &mut String, data: &[u8]) {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            s.push(if i <= c.len() { ABC[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
}

/// A picture reduced to at most 256 colours, which is what Sixel can carry.
struct Indexed {
    w: u32,
    h: u32,
    px: Vec<u8>,
    palette: Vec<[u8; 3]>,
}

impl Indexed {
    fn new(img: &RgbImage) -> Self {
        let (w, h) = img.dimensions();
        // Logos and screenshots often fit as they are.
        let mut exact: HashMap<[u8; 3], u8> = HashMap::new();
        let mut palette = Vec::new();
        let mut px = Vec::with_capacity((w * h) as usize);
        for p in img.pixels() {
            let i = match exact.get(&p.0) {
                Some(i) => *i,
                None if palette.len() < 256 => {
                    palette.push(p.0);
                    exact.insert(p.0, (palette.len() - 1) as u8);
                    (palette.len() - 1) as u8
                }
                None => break,
            };
            px.push(i);
        }
        if px.len() < (w * h) as usize {
            palette = median_cut(img);
            px = dither(img, &palette);
        }
        Indexed { w, h, px, palette }
    }

    /// Write the part at x,y of size w,h as one Sixel picture.
    fn sixel(&self, s: &mut String, x: u32, y: u32, w: u32, h: u32) {
        let (w, h) = (w.min(self.w - x) as usize, h.min(self.h - y) as usize);
        let row = |yy: usize| {
            let start = (y as usize + yy) * self.w as usize + x as usize;
            &self.px[start..start + w]
        };
        let mut used = [false; 256];
        for yy in 0..h {
            row(yy).iter().for_each(|p| used[*p as usize] = true);
        }
        let _ = write!(s, "\x1bP0;1;0q\"1;1;{w};{h}");
        for (i, c) in self.palette.iter().enumerate().filter(|(i, _)| used[*i]) {
            let pct = |v: u8| (v as u32 * 100 + 127) / 255;
            let _ = write!(s, "#{i};2;{};{};{}", pct(c[0]), pct(c[1]), pct(c[2]));
        }
        // A band is six rows; each colour in it is one pass of six-bit columns.
        let mut bits: Vec<Vec<u8>> = vec![Vec::new(); 256];
        for top in (0..h).step_by(6) {
            let mut order = Vec::new();
            for yy in top..(top + 6).min(h) {
                for (xx, p) in row(yy).iter().enumerate() {
                    let b = &mut bits[*p as usize];
                    if b.is_empty() {
                        b.resize(w, 0);
                        order.push(*p);
                    }
                    b[xx] |= 1 << (yy - top);
                }
            }
            for (n, p) in order.iter().enumerate() {
                if n > 0 {
                    s.push('$');
                }
                let _ = write!(s, "#{p}");
                let b = &mut bits[*p as usize];
                let end = b.iter().rposition(|v| *v != 0).map_or(0, |e| e + 1);
                for run in b[..end].chunk_by(|a, b| a == b) {
                    let ch = (63 + run[0]) as char;
                    if run.len() > 3 {
                        let _ = write!(s, "!{}{ch}", run.len());
                    } else {
                        (0..run.len()).for_each(|_| s.push(ch));
                    }
                }
                b.clear();
            }
            if top + 6 < h {
                s.push('-');
            }
        }
        s.push_str("\x1b\\");
    }
}

fn bucket(c: [u8; 3]) -> usize {
    (c[0] as usize >> 3) << 10 | (c[1] as usize >> 3) << 5 | c[2] as usize >> 3
}

pub fn median_cut(img: &RgbImage) -> Vec<[u8; 3]> {
    // Count and sum per 15-bit colour, so palette entries are true averages.
    let mut hist = vec![[0u64; 4]; 1 << 15];
    for p in img.pixels() {
        let b = &mut hist[bucket(p.0)];
        b[0] += 1;
        (0..3).for_each(|i| b[i + 1] += p.0[i] as u64);
    }
    let colors: Vec<[u64; 4]> = hist.into_iter().filter(|b| b[0] > 0).collect();
    let mean = |c: &[u64; 4], i: usize| c[i + 1] / c[0];
    // The channel a box is widest in, and how much splitting it would help.
    let spread = |b: &[[u64; 4]]| -> (u64, usize) {
        let count: u64 = b.iter().map(|c| c[0]).sum();
        (0..3)
            .map(|i| {
                let (lo, hi) = b.iter().fold((255, 0), |(l, h), c| (mean(c, i).min(l), mean(c, i).max(h)));
                ((hi - lo) * (hi - lo) * (count as f64).sqrt() as u64, i)
            })
            .max()
            .unwrap()
    };
    let first = spread(&colors);
    let mut boxes = vec![(first, colors)];
    while boxes.len() < 256 {
        let (at, _) = boxes.iter().enumerate().max_by_key(|(_, b)| b.0.0).unwrap();
        if boxes[at].1.len() < 2 || boxes[at].0.0 == 0 {
            break;
        }
        let ((_, ch), mut b) = boxes.swap_remove(at);
        b.sort_unstable_by_key(|c| mean(c, ch));
        let half: u64 = b.iter().map(|c| c[0]).sum::<u64>() / 2;
        let mut seen = 0;
        let cut = b.iter().position(|c| {
            seen += c[0];
            seen > half
        });
        let rest = b.split_off(cut.unwrap_or(0).clamp(1, b.len() - 1));
        boxes.push((spread(&b), b));
        boxes.push((spread(&rest), rest));
    }
    boxes
        .iter()
        .map(|(_, b)| {
            let sum = b.iter().fold([0u64; 4], |a, c| std::array::from_fn(|i| a[i] + c[i]));
            std::array::from_fn(|i| (sum[i + 1] / sum[0]) as u8)
        })
        .collect()
}

/// Floyd-Steinberg, so gradients such as skies do not turn into bands.
fn dither(img: &RgbImage, palette: &[[u8; 3]]) -> Vec<u8> {
    let w = img.width() as usize;
    let mut nearest: Vec<u16> = vec![u16::MAX; 1 << 15];
    let mut out = Vec::with_capacity(w * img.height() as usize);
    // Carried error in sixteenths, with a spare pixel at each end.
    let (mut now, mut next) = (vec![[0i32; 3]; w + 2], vec![[0i32; 3]; w + 2]);
    for row in img.rows() {
        for (x, p) in row.enumerate() {
            let c: [u8; 3] = std::array::from_fn(|i| (p.0[i] as i32 + now[x + 1][i] / 16).clamp(0, 255) as u8);
            let slot = &mut nearest[bucket(c)];
            if *slot == u16::MAX {
                let mid = c.map(|v| (v & !7) as i32 + 4);
                let dist = |q: &[u8; 3]| (0..3).map(|i| (q[i] as i32 - mid[i]).pow(2)).sum::<i32>();
                *slot = palette.iter().enumerate().min_by_key(|(_, q)| dist(q)).unwrap().0 as u16;
            }
            let q = palette[*slot as usize];
            for i in 0..3 {
                let e = c[i] as i32 - q[i] as i32;
                now[x + 2][i] += e * 7;
                next[x][i] += e * 3;
                next[x + 1][i] += e * 5;
                next[x + 2][i] += e;
            }
            out.push(*slot as u8);
        }
        std::mem::swap(&mut now, &mut next);
        next.fill([0; 3]);
    }
    out
}

#[derive(Default, PartialEq, Debug)]
struct Answer {
    kitty: bool,
    sixel: bool,
    cell: Option<CellPx>,
}

/// Write the questions and collect whatever comes back. Every terminal answers
/// the last one (device attributes), so its reply ends the wait.
fn ask_terminal() -> Vec<u8> {
    let mut out = std::io::stdout();
    let asked = out
        .write_all(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[16t\x1b[c")
        .and_then(|_| out.flush());
    let mut got = Vec::new();
    if asked.is_err() {
        return got;
    }
    let until = Instant::now() + Duration::from_secs(1);
    while attributes(&got).is_none() {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || !read_some(&mut got, left) {
            break;
        }
    }
    got
}

#[cfg(unix)]
fn read_some(got: &mut Vec<u8>, left: Duration) -> bool {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    let mut stdin = std::io::stdin().lock();
    let wait = Timespec { tv_sec: left.as_secs() as _, tv_nsec: left.subsec_nanos() as _ };
    let ready = poll(&mut [PollFd::new(&stdin, PollFlags::IN)], Some(&wait));
    if !matches!(ready, Ok(n) if n > 0) {
        return false;
    }
    let mut buf = [0u8; 256];
    match stdin.read(&mut buf) {
        Ok(n) if n > 0 => {
            got.extend_from_slice(&buf[..n]);
            true
        }
        _ => false,
    }
}

/// The Windows console hands replies over as key presses.
#[cfg(windows)]
fn read_some(got: &mut Vec<u8>, left: Duration) -> bool {
    use crossterm_winapi::{Console, Handle, InputRecord};
    let Ok(console) = Handle::current_in_handle().map(Console::from) else { return false };
    let until = Instant::now() + left;
    while console.number_of_console_input_events().unwrap_or(0) == 0 {
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    if let Ok(InputRecord::KeyEvent(k)) = console.read_single_input_event() {
        if k.key_down && (1..128).contains(&k.u_char) {
            got.push(k.u_char as u8);
        }
    }
    true
}

/// The parameters of a `CSI ? ... c` reply.
fn attributes(got: &[u8]) -> Option<Vec<u32>> {
    let s = String::from_utf8_lossy(got);
    s.split("\x1b[?").skip(1).find_map(|r| {
        let end = r.find(|c: char| !c.is_ascii_digit() && c != ';')?;
        r[end..].starts_with('c').then(|| r[..end].split(';').filter_map(|n| n.parse().ok()).collect())
    })
}

fn parse_answer(got: &[u8]) -> Answer {
    let s = String::from_utf8_lossy(got);
    let cell = s.split("\x1b[6;").nth(1).and_then(|r| {
        let (h, w) = r.split_once('t')?.0.split_once(';')?;
        Some((w.parse().ok()?, h.parse().ok()?))
    });
    Answer {
        kitty: s.contains("\x1b_Gi=31;OK"),
        // The first number is the terminal class; the rest are features, 4 being Sixel.
        sixel: attributes(got).is_some_and(|a| a.iter().skip(1).any(|n| *n == 4)),
        cell: cell.filter(|(w, h)| *w > 0 && *h > 0),
    }
}

fn cell_from_window() -> Option<CellPx> {
    let s = crossterm::terminal::window_size().ok()?;
    if s.columns == 0 || s.rows == 0 {
        return None;
    }
    let cell = ((s.width / s.columns) as u32, (s.height / s.rows) as u32);
    (cell.0 > 0 && cell.1 > 0).then_some(cell)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_terminal_replies() {
        let sixel = parse_answer(b"\x1b[6;20;10t\x1b[?61;4;6;7;14;21;22;23;24;28;32;42c");
        assert_eq!(sixel, Answer { kitty: false, sixel: true, cell: Some((10, 20)) });
        let kitty = parse_answer(b"\x1b_Gi=31;OK\x1b\\\x1b[6;18;9t\x1b[?62;c");
        assert_eq!(kitty, Answer { kitty: true, sixel: false, cell: Some((9, 18)) });
        // Class 4 alone is not Sixel, and an unfinished reply is not a reply.
        assert!(!parse_answer(b"\x1b[?4c").sixel);
        assert!(attributes(b"\x1b[?61;4").is_none());
    }

    #[test]
    fn base64_pads() {
        for (raw, want) in [("M", "TQ=="), ("Ma", "TWE="), ("Man", "TWFu")] {
            let mut s = String::new();
            base64(&mut s, raw.as_bytes());
            assert_eq!(s, want);
        }
    }

    /// Decode what `sixel` wrote, to palette numbers (None = not drawn).
    fn decode(s: &str, w: usize, h: usize) -> Vec<Option<u8>> {
        let body = s.strip_prefix(&format!("\x1bP0;1;0q\"1;1;{w};{h}")).unwrap().strip_suffix("\x1b\\").unwrap();
        let b = body.as_bytes();
        let mut px = vec![None; w * h];
        let (mut i, mut x, mut y, mut color) = (0, 0, 0, 0u8);
        let number = |i: &mut usize| {
            let start = *i;
            while *i < b.len() && b[*i].is_ascii_digit() {
                *i += 1;
            }
            body[start..*i].parse::<usize>().unwrap()
        };
        while i < b.len() {
            i += 1;
            let mut n = 1;
            match b[i - 1] {
                b'#' => {
                    color = number(&mut i) as u8;
                    while i < b.len() && b[i] == b';' {
                        i += 1;
                        number(&mut i);
                    }
                    continue;
                }
                b'$' => {
                    x = 0;
                    continue;
                }
                b'-' => {
                    (x, y) = (0, y + 6);
                    continue;
                }
                b'!' => {
                    n = number(&mut i);
                    i += 1;
                }
                _ => {}
            }
            let bits = b[i - 1] - 63;
            for _ in 0..n {
                for k in (0..6).filter(|k| bits >> k & 1 == 1) {
                    px[(y + k) * w + x] = Some(color);
                }
                x += 1;
            }
        }
        px
    }

    #[test]
    fn sixel_draws_every_pixel_of_the_part() {
        let img = RgbImage::from_fn(40, 31, |x, y| image::Rgb([(x * 6) as u8, (y * 8) as u8, (x * y) as u8]));
        let idx = Indexed::new(&img);
        assert_eq!(idx.palette.len(), 256);
        let (x, y, w, h) = (7, 5, 30, 20);
        let mut s = String::new();
        idx.sixel(&mut s, x, y, w, h);
        let got = decode(&s, w as usize, h as usize);
        for yy in 0..h {
            for xx in 0..w {
                let want = idx.px[((y + yy) * 40 + x + xx) as usize];
                assert_eq!(got[(yy * w + xx) as usize], Some(want), "at {xx},{yy}");
            }
        }
    }

    #[test]
    fn few_colours_stay_exact() {
        let img = RgbImage::from_fn(16, 16, |x, y| image::Rgb([(x * 16) as u8, (y * 16) as u8, 200]));
        let idx = Indexed::new(&img);
        for (p, i) in img.pixels().zip(&idx.px) {
            assert_eq!(p.0, idx.palette[*i as usize]);
        }
    }

    #[test]
    fn text_over_an_image_is_left_alone() {
        let mut grid = Grid::new(10, 6, Rgb::WHITE);
        let data = std::sync::Arc::new(vec![9u8, 9, 9, 255]);
        // The picture starts two rows above the screen.
        grid.images.push(ImageRef { data: parley::fontique::Blob::new(data), width: 1, height: 1, x: 1, y: -2, cols: 8, rows: 6 });
        for y in 0..4 {
            for x in 1..9 {
                grid.cells[y * 10 + x].img = 1;
            }
        }
        grid.cells[2 * 10 + 4].img = 0;
        let mut gfx = Gfx::detect(Some(Protocol::Blocks));
        gfx.protocol = Protocol::Sixel;
        gfx.cell = (10, 20);
        let tiles = gfx.tiles(&grid);
        let mut seen = vec![0; 60];
        for t in &tiles {
            assert_eq!(t.from, (t.at.0 as u32 - 1, t.at.1 as u32 + 2));
            for y in t.at.1..t.at.1 + t.size.1 {
                for x in t.at.0..t.at.0 + t.size.0 {
                    seen[y as usize * 10 + x as usize] += 1;
                }
            }
        }
        for (i, c) in grid.cells.iter().enumerate() {
            assert_eq!(seen[i], c.img, "cell {i}");
        }
    }
}
