//! A small canvas for the touch screen: rectangles, text and the timecode's
//! own digits, drawn in memory.

use std::collections::HashMap;

use fontdue::{Font, FontSettings, Metrics};

/// 0xRRGGBB
pub type Color = u32;

/// The digits of the web GUI (page.html, `GLYPH`), 10 units wide and 22
/// high, as the middle line of a stroke 2.5 units thick.
const DIGITS: [&str; 11] = [
    "M4.3 1.3H5.7a3 3 0 0 1 3 3V17.7a3 3 0 0 1 -3 3H4.3a3 3 0 0 1 -3 -3V4.3a3 3 0 0 1 3 -3",
    "M1.9 4.9L5.6 1.6V22",
    "M1.3 6V4.3a3 3 0 0 1 3 -3H5.7a3 3 0 0 1 3 3V7.4L7.8 10.6L1.7 20.7H9.2",
    "M1.3 5.4V4.3a3 3 0 0 1 3 -3H5.7a3 3 0 0 1 3 3V7.5a3 3 0 0 1 -3 3H3.6M5.7 10.5a3 3 0 0 1 3 3V17.7a3 3 0 0 1 -3 3H4.3a3 3 0 0 1 -3 -3V16.6",
    "M5.4 0L1.4 14.6H9.8M7.2 9V22",
    "M8.6 1.3H1.8V9.4H5.7a3 3 0 0 1 3 3V17.7a3 3 0 0 1 -3 3H4.3a3 3 0 0 1 -3 -3V16.6",
    "M8.7 5.2V4.3a3 3 0 0 0 -3 -3H4.3a3 3 0 0 0 -3 3V17.7a3 3 0 0 0 3 3H5.7a3 3 0 0 0 3 -3V12.6a3 3 0 0 0 -3 -3H1.3",
    "M0.6 1.3H8.4L3.9 22",
    "M4.3 10.5a3 3 0 0 1 -3 -3V4.3a3 3 0 0 1 3 -3H5.7a3 3 0 0 1 3 3V7.5a3 3 0 0 1 -3 3H4.3a3 3 0 0 0 -3 3V17.7a3 3 0 0 0 3 3H5.7a3 3 0 0 0 3 -3V13.5a3 3 0 0 0 -3 -3",
    "M1.3 16.8V17.7a3 3 0 0 0 3 3H5.7a3 3 0 0 0 3 -3V4.3a3 3 0 0 0 -3 -3H4.3a3 3 0 0 0 -3 3V9.4a3 3 0 0 0 3 3H8.7",
    "M2 11H8",
];
const STROKE: f32 = 2.5;
const DIGIT_W: f32 = 10.0;
const DIGIT_H: f32 = 22.0;
/// Width of `00:00:00:00` in the same units.
const TIMECODE_W: f32 = 8.0 * 11.6 + 3.0 * 5.4 - 1.6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    /// Whether the point is inside, or at most `margin` outside.
    pub fn has(&self, (x, y): (i32, i32), margin: i32) -> bool {
        x >= self.x - margin && x < self.x + self.w + margin && y >= self.y - margin && y < self.y + self.h + margin
    }

    pub fn inset(&self, by: i32) -> Self {
        Self::new(self.x + by, self.y + by, self.w - 2 * by, self.h - 2 * by)
    }
}

/// How much of each pixel a shape covers.
struct Mask {
    w: usize,
    cover: Vec<u8>,
}

pub struct Canvas {
    pub w: i32,
    pub h: i32,
    pub px: Vec<Color>,
    fonts: [Font; 2],
    glyphs: HashMap<(char, u32, bool), (Metrics, Vec<u8>)>,
    /// The timecode digits, at the scale last asked for.
    digits: (f32, Vec<Mask>),
}

impl Canvas {
    pub fn new(w: i32, h: i32) -> Self {
        let font = |bytes: &[u8]| Font::from_bytes(bytes, FontSettings::default()).expect("the font is in the program");
        Self {
            w,
            h,
            px: vec![0; (w * h) as usize],
            fonts: [font(include_bytes!("DejaVuSans.ttf")), font(include_bytes!("DejaVuSans-Bold.ttf"))],
            glyphs: HashMap::new(),
            digits: (0.0, Vec::new()),
        }
    }

    fn blend(&mut self, x: i32, y: i32, c: Color, cover: u8) {
        if cover == 0 || x < 0 || y < 0 || x >= self.w || y >= self.h {
            return;
        }
        let p = &mut self.px[(y * self.w + x) as usize];
        let a = u32::from(cover);
        let mix = |shift: u32| {
            let (old, new) = (*p >> shift & 255, c >> shift & 255);
            ((old * (255 - a) + new * a + 127) / 255) << shift
        };
        *p = mix(16) | mix(8) | mix(0);
    }

    pub fn clear(&mut self, c: Color) {
        self.px.fill(c);
    }

    pub fn fill(&mut self, r: Rect, c: Color) {
        let (x0, x1) = (r.x.clamp(0, self.w), (r.x + r.w).clamp(0, self.w));
        for y in r.y.max(0)..(r.y + r.h).min(self.h) {
            if x1 > x0 {
                self.px[(y * self.w + x0) as usize..(y * self.w + x1) as usize].fill(c);
            }
        }
    }

    /// A filled rectangle with rounded, smooth corners.
    pub fn round(&mut self, r: Rect, radius: i32, c: Color) {
        let rad = radius as f32;
        for y in 0..r.h {
            for x in 0..r.w {
                let near = |v: i32, len: i32| (rad - v as f32 - 0.5).max(v as f32 + 0.5 - (len as f32 - rad)).max(0.0);
                let out = near(x, r.w).hypot(near(y, r.h)) - rad;
                self.blend(r.x + x, r.y + y, c, ((0.5 - out).clamp(0.0, 1.0) * 255.0) as u8);
            }
        }
    }

    /// An outline `line` thick around `inside`.
    pub fn frame(&mut self, r: Rect, radius: i32, line: i32, c: Color, inside: Color) {
        self.round(r, radius, c);
        self.round(r.inset(line), (radius - line).max(0), inside);
    }

    /// Diagonal stripes: "not known" or "not in use".
    pub fn hatch(&mut self, r: Rect, a: Color, b: Color) {
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                self.blend(x, y, if (x + y).rem_euclid(12) < 5 { a } else { b }, 255);
            }
        }
    }

    fn font(bold: bool) -> usize {
        usize::from(bold)
    }

    pub fn text_w(&self, text: &str, size: i32, bold: bool) -> i32 {
        let font = &self.fonts[Self::font(bold)];
        text.chars().map(|c| font.metrics(c, size as f32).advance_width).sum::<f32>().ceil() as i32
    }

    /// Draws with the baseline at `y`; returns where the text ends.
    pub fn text(&mut self, x: i32, y: i32, size: i32, bold: bool, c: Color, text: &str) -> i32 {
        let mut at = x as f32;
        for ch in text.chars() {
            let key = (ch, size as u32, bold);
            let font = &self.fonts[Self::font(bold)];
            let (m, cover) = self.glyphs.remove(&key).unwrap_or_else(|| font.rasterize(ch, size as f32));
            let (left, top) = (at.round() as i32 + m.xmin, y - m.ymin - m.height as i32);
            for (i, &a) in cover.iter().enumerate() {
                self.blend(left + (i % m.width) as i32, top + (i / m.width) as i32, c, a);
            }
            at += m.advance_width;
            self.glyphs.insert(key, (m, cover));
        }
        at.ceil() as i32
    }

    pub fn text_right(&mut self, x: i32, y: i32, size: i32, bold: bool, c: Color, text: &str) -> i32 {
        let left = x - self.text_w(text, size, bold);
        self.text(left, y, size, bold, c, text);
        left
    }

    /// Centred in `r`, in both directions.
    pub fn text_mid(&mut self, r: Rect, size: i32, bold: bool, c: Color, text: &str) {
        let x = r.x + (r.w - self.text_w(text, size, bold)) / 2;
        self.text(x, r.y + r.h / 2 + (size as f32 * 0.36).round() as i32, size, bold, c, text);
    }

    /// `text`, cut to `width` pixels. The end stays: that is where ports
    /// and channels differ ("DJI receiver 1", "DJI receiver 2").
    pub fn fit(&self, text: &str, width: i32, size: i32, bold: bool) -> String {
        if self.text_w(text, size, bold) <= width {
            return text.to_string();
        }
        let chars: Vec<char> = text.chars().collect();
        let tail: String = chars[chars.len().saturating_sub(2)..].iter().collect();
        for keep in (0..chars.len().saturating_sub(2)).rev() {
            let head: String = chars[..keep].iter().collect();
            let cut = format!("{}…{tail}", head.trim_end());
            if self.text_w(&cut, size, bold) <= width {
                return cut;
            }
        }
        tail
    }

    /// The height of a timecode drawn `w` pixels wide.
    pub fn timecode_h(w: i32) -> i32 {
        (w as f32 / TIMECODE_W * DIGIT_H).ceil() as i32
    }

    /// `text` is `HH:MM:SS:FF`, or the same with dashes.
    pub fn timecode(&mut self, x: i32, y: i32, w: i32, c: Color, text: &str) {
        let scale = w as f32 / TIMECODE_W;
        if self.digits.0 != scale {
            self.digits = (scale, DIGITS.iter().map(|d| stroke(d, scale)).collect());
        }
        let masks = std::mem::take(&mut self.digits.1);
        let mut at = 0.0;
        for (i, ch) in text.chars().take(11).enumerate() {
            if i % 3 == 2 {
                let side = (2.6 * scale).round() as i32;
                for dot in [6.0, 13.4] {
                    let left = x + ((at + 0.6) * scale).round() as i32;
                    self.fill(Rect::new(left, y + (dot * scale).round() as i32, side, side), c);
                }
                at += 5.4;
                continue;
            }
            let mask = &masks[ch.to_digit(10).map_or(10, |d| d as usize)];
            let left = x + (at * scale).round() as i32;
            for (i, &a) in mask.cover.iter().enumerate() {
                self.blend(left + (i % mask.w) as i32, y + (i / mask.w) as i32, c, a);
            }
            at += 11.6;
        }
        self.digits.1 = masks;
    }
}

/// Rasterises one digit: every pixel by its distance to the stroke's line.
fn stroke(path: &str, scale: f32) -> Mask {
    let lines = flatten(path);
    let (w, h) = ((DIGIT_W * scale).ceil() as usize + 1, (DIGIT_H * scale).ceil() as usize);
    let mut cover = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            let p = ((x as f32 + 0.5) / scale, (y as f32 + 0.5) / scale);
            let near = lines.iter().map(|&(a, b)| distance(p, a, b)).fold(f32::MAX, f32::min);
            cover.push((((STROKE / 2.0 - near) * scale + 0.5).clamp(0.0, 1.0) * 255.0) as u8);
        }
    }
    Mask { w, cover }
}

type Point = (f32, f32);

fn distance(p: Point, a: Point, b: Point) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let len = dx * dx + dy * dy;
    let t = if len == 0.0 { 0.0 } else { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len).clamp(0.0, 1.0) };
    (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
}

/// The path as line pieces. Knows what [`DIGITS`] uses: M, L, H, V and
/// quarter-circle arcs (`a`).
fn flatten(path: &str) -> Vec<(Point, Point)> {
    let mut out = Vec::new();
    let mut at = (0.0, 0.0);
    let mut rest = path;
    while let Some(op) = rest.chars().next() {
        let end = rest[1..].find(|c: char| c.is_ascii_alphabetic()).map_or(rest.len(), |i| i + 1);
        let n: Vec<f32> = rest[1..end].split_whitespace().filter_map(|t| t.parse().ok()).collect();
        rest = &rest[end..];
        let from = at;
        match (op, n.as_slice()) {
            ('M', &[x, y]) => {
                at = (x, y);
                continue;
            }
            ('L', &[x, y]) => at = (x, y),
            ('H', &[x]) => at.0 = x,
            ('V', &[y]) => at.1 = y,
            ('a', &[r, _, _, _, sweep, dx, dy]) => {
                // The centre lies straight beside or straight below/above.
                let beside = ((-dx).signum() == dy.signum()) == (sweep == 1.0);
                let centre = if beside { (from.0 + dx, from.1) } else { (from.0, from.1 + dy) };
                let start = (from.1 - centre.1).atan2(from.0 - centre.0);
                let turn = if sweep == 1.0 { 1.0 } else { -1.0 } * std::f32::consts::FRAC_PI_2;
                for i in 1..=8 {
                    let a = start + turn * i as f32 / 8.0;
                    let next = (centre.0 + r * a.cos(), centre.1 + r * a.sin());
                    out.push((at, next));
                    at = next;
                }
                at = (from.0 + dx, from.1 + dy);
                continue;
            }
            _ => unreachable!("digit paths are fixed: {op} {n:?}"),
        }
        out.push((from, at));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digit_paths_are_closed_curves_within_their_box() {
        for d in DIGITS {
            for (a, b) in flatten(d) {
                for (x, y) in [a, b] {
                    assert!((-0.01..=DIGIT_W).contains(&x) && (-0.01..=DIGIT_H).contains(&y), "{d}: {x},{y}");
                }
                assert!((a.0 - b.0).hypot(a.1 - b.1) < 22.1);
            }
        }
        // The zero ends where it began.
        let zero = flatten(DIGITS[0]);
        let (first, last) = (zero[0].0, zero[zero.len() - 1].1);
        assert!((first.0 - last.0).abs() < 0.01 && (first.1 - last.1).abs() < 0.01);
    }

    #[test]
    fn a_cut_text_keeps_its_end() {
        let c = Canvas::new(10, 10);
        assert_eq!(c.fit("CH1", 100, 14, true), "CH1");
        let cut = c.fit("DJI Wireless USBC 2", 100, 14, true);
        assert!(cut.starts_with("DJI") && cut.ends_with("… 2"), "{cut}");
        assert!(c.text_w(&cut, 14, true) <= 100);
    }

    #[test]
    fn drawing_outside_the_canvas_is_harmless() {
        let mut c = Canvas::new(20, 20);
        c.round(Rect::new(-10, -10, 60, 60), 5, 0xffffff);
        c.fill(Rect::new(30, 30, 10, 10), 0xff0000);
        c.text(-5, 200, 30, true, 0xffffff, "Hello");
        c.timecode(-10, -10, 100, 0xffffff, "12:34:56:78");
        c.hatch(Rect::new(15, 15, 30, 30), 1, 2);
    }
}
