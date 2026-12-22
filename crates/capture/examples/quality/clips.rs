//! Deterministic test pictures, drawn in code at 1920x1080. A clip is a function of the tick (1/60
//! s), so a 30 fps clip shows the same motion by taking every other tick.

pub const WIDTH: usize = 1920;
pub const HEIGHT: usize = 1080;
const TEXTURE: usize = 512;

type Rgb = [u8; 3];

/// A BGRA image, as Desktop Duplication hands the pipeline.
pub struct Canvas {
    pub bgra: Vec<u8>,
    width: usize,
    height: usize,
}

impl Canvas {
    pub fn new() -> Self {
        Self::cropped(WIDTH, HEIGHT)
    }

    /// Only the top left of the picture, to keep tests quick.
    pub fn cropped(width: usize, height: usize) -> Self {
        Self {
            bgra: vec![255; width * height * 4],
            width,
            height,
        }
    }

    fn put(&mut self, x: i32, y: i32, c: Rgb) {
        if x >= 0 && y >= 0 && (x as usize) < self.width && (y as usize) < self.height {
            let i = (y as usize * self.width + x as usize) * 4;
            self.bgra[i..i + 3].copy_from_slice(&[c[2], c[1], c[0]]);
        }
    }

    fn blend(&mut self, x: i32, y: i32, c: Rgb, alpha: f32) {
        if x >= 0 && y >= 0 && (x as usize) < self.width && (y as usize) < self.height {
            let i = (y as usize * self.width + x as usize) * 4;
            for (k, v) in [c[2], c[1], c[0]].into_iter().enumerate() {
                let old = f32::from(self.bgra[i + k]);
                self.bgra[i + k] = (old + (f32::from(v) - old) * alpha) as u8;
            }
        }
    }

    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, c: Rgb) {
        for y in y.max(0)..(y + h).min(self.height as i32) {
            for x in x.max(0)..(x + w).min(self.width as i32) {
                self.put(x, y, c);
            }
        }
    }
}

fn hash(mut v: u64) -> u64 {
    v = v.wrapping_add(0x9e37_79b9_7f4a_7c15);
    v = (v ^ (v >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    v = (v ^ (v >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    v ^ (v >> 31)
}

fn unit(v: u64) -> f32 {
    (hash(v) >> 40) as f32 / (1u64 << 24) as f32
}

/// One of 96 made-up letters in an 8x14 cell: one-pixel strokes with a faint second column, the
/// detail that real antialiased text has.
fn glyph(c: &mut Canvas, x: i32, y: i32, code: u64, colour: Rgb) {
    const STROKES: [(i32, i32, i32, i32); 11] = [
        (1, 2, 0, 5),
        (1, 7, 0, 5),
        (5, 2, 0, 5),
        (5, 7, 0, 5),
        (3, 2, 0, 10),
        (1, 2, 5, 0),
        (1, 7, 5, 0),
        (1, 11, 5, 0),
        (1, 4, 1, 1),
        (5, 4, -1, 1),
        (1, 9, 1, 0),
    ];
    let h = hash(code % 96);
    let first = (h % 11) as usize;
    for (i, &(sx, sy, dx, dy)) in STROKES.iter().enumerate() {
        if i != first && (h >> (8 + i)) & 3 != 0 {
            continue;
        }
        let diagonal = dx.abs() == 1 && dy == 1;
        let length = if diagonal { 5 } else { dx.max(dy).max(1) };
        for s in 0..length {
            let (px, py) = if diagonal {
                (x + sx + dx * s, y + sy + s)
            } else {
                (x + sx + dx.min(1) * s, y + sy + dy.min(1) * s)
            };
            c.put(px, py, colour);
            c.blend(px + 1, py, colour, 0.3);
        }
    }
}

/// A line of space-separated words; returns nothing past `max` columns.
fn words(c: &mut Canvas, x: i32, y: i32, seed: u64, max: i32, palette: &[Rgb]) {
    let mut column = 0;
    for word in 0..14u64 {
        let h = hash(seed * 31 + word);
        let length = 2 + (h % 9) as i32;
        if column + length > max || h % 11 == 10 {
            break;
        }
        let colour = palette[(h >> 8) as usize % palette.len()];
        for i in 0..length {
            glyph(c, x + (column + i) * 8, y, hash(h + i as u64), colour);
        }
        column += length + 1;
    }
}

const SYNTAX: [Rgb; 7] = [
    [212, 212, 212],
    [86, 156, 214],
    [206, 145, 120],
    [106, 153, 85],
    [220, 220, 170],
    [197, 134, 192],
    [244, 71, 71],
];

/// An editor: still, then reading-speed scrolling, still, then a fast flick, every 3 s.
fn ide(c: &mut Canvas, tick: u32) {
    let t = tick as i32;
    let phase = t % 180;
    let scroll = t / 180 * (80 * 3 + 50 * 19)
        + (phase - 30).clamp(0, 80) * 3
        + (phase - 130).clamp(0, 50) * 19;
    c.rect(0, 0, WIDTH as i32, HEIGHT as i32, [30, 30, 30]);
    let first = scroll / 18;
    for row in 0..62 {
        let line = (first + row) as u64;
        let y = 36 + row * 18 - scroll % 18;
        let digits = [line / 100 % 10, line / 10 % 10, line % 10];
        for (i, d) in digits.into_iter().enumerate() {
            glyph(c, 296 + i as i32 * 8, y, 200 + d, [133, 133, 133]);
        }
        let indent = (hash(line / 4 + 7) % 5) as i32 * 32;
        if hash(line) % 7 != 0 {
            words(c, 340 + indent, y, line, 120, &SYNTAX);
        }
    }
    c.rect(0, 0, WIDTH as i32, 34, [50, 50, 51]);
    words(c, 16, 9, 9001, 100, &[[204, 204, 204]]);
    c.rect(0, 34, 270, HEIGHT as i32 - 34, [37, 37, 38]);
    for row in 0..50 {
        words(c, 20, 50 + row * 20, 5000 + row as u64, 26, &[[204; 3]]);
    }
    c.rect(0, HEIGHT as i32 - 22, WIDTH as i32, 22, [0, 122, 204]);
    words(c, 16, HEIGHT as i32 - 18, 9002, 90, &[[255; 3]]);
}

/// A desktop that barely changes: typing, a blinking caret, a clock and the pointer.
fn desktop(c: &mut Canvas, tick: u32) {
    for y in 0..c.height {
        for x in 0..c.width {
            let v = ((x + y * 2) * 90 / (WIDTH + HEIGHT * 2)) as u8;
            c.put(x as i32, y as i32, [20 + v / 3, 60 + v / 2, 120 + v]);
        }
    }
    for icon in 0..8u64 {
        let y = 30 + icon as i32 * 110;
        let h = hash(icon + 40).to_le_bytes();
        c.rect(40, y, 56, 56, [h[0], h[1], h[2]]);
        c.rect(52, y + 12, 32, 32, [h[3], h[4], h[5]]);
        words(c, 28, y + 66, 6000 + icon, 10, &[[255; 3]]);
    }
    for (w, (x, y, width, height)) in [(200, 80, 900, 720), (1000, 260, 820, 640)]
        .into_iter()
        .enumerate()
    {
        c.rect(x - 1, y - 1, width + 2, height + 2, [90, 90, 90]);
        c.rect(x, y, width, 32, [240, 240, 240]);
        words(c, x + 12, y + 8, 7000 + w as u64, 40, &[[20; 3]]);
        c.rect(x, y + 32, width, height - 32, [252, 252, 252]);
        for row in 0..(height - 120) / 20 {
            let seed = 8000 + w as u64 * 100 + row as u64;
            let ink = [[25, 25, 25], [25, 25, 25], [0, 90, 190]];
            words(c, x + 20, y + 48 + row * 20, seed, width / 8 - 6, &ink);
        }
    }
    let typed = (tick / 7) as i32;
    for i in 0..typed {
        if hash(i as u64 + 1234) % 6 != 0 {
            glyph(c, 220 + i * 8, 772, hash(i as u64), [25, 25, 25]);
        }
    }
    if (tick / 32) % 2 == 0 {
        c.rect(220 + typed * 8, 772, 2, 14, [0, 0, 0]);
    }
    c.rect(0, HEIGHT as i32 - 48, WIDTH as i32, 48, [32, 32, 36]);
    for i in 0..12u64 {
        let h = hash(i + 90).to_le_bytes();
        let x = 720 + i as i32 * 48;
        c.rect(x, HEIGHT as i32 - 40, 32, 32, [h[0], h[1], h[2]]);
    }
    for i in 0..5 {
        let code = 200 + u64::from((tick / 60 + 34) >> i) % 10;
        glyph(c, 1840 - i * 8, HEIGHT as i32 - 30, code, [255, 255, 255]);
    }
    let a = tick as f32 / 50.0;
    let (px, py) = (
        1150 + (a.cos() * 220.0) as i32,
        560 + (a.sin() * 160.0) as i32,
    );
    for row in 0..18 {
        for column in 0..=row.min(11) {
            let edge = column == 0 || column == row.min(11) || row == 17;
            c.put(px + column, py + row, if edge { [0; 3] } else { [255; 3] });
        }
    }
}

/// Smooth value noise in several octaves, tiling.
fn noise_texture(seed: u64) -> Vec<f32> {
    let mut out = vec![0.0; TEXTURE * TEXTURE];
    let mut weight = 0.5;
    for cell in [64usize, 16, 4, 1] {
        let n = TEXTURE / cell;
        let lattice = |x: usize, y: usize| unit(seed + (((y % n) * n + x % n) * 8 + cell) as u64);
        for y in 0..TEXTURE {
            for x in 0..TEXTURE {
                let (cx, cy) = (x / cell, y / cell);
                let (fx, fy) = (
                    (x % cell) as f32 / cell as f32,
                    (y % cell) as f32 / cell as f32,
                );
                let top = lattice(cx, cy) * (1.0 - fx) + lattice(cx + 1, cy) * fx;
                let bottom = lattice(cx, cy + 1) * (1.0 - fx) + lattice(cx + 1, cy + 1) * fx;
                out[y * TEXTURE + x] += (top * (1.0 - fy) + bottom * fy) * weight;
            }
        }
        weight *= 0.62;
    }
    out
}

fn sample(t: &[f32], u: f32, v: f32) -> f32 {
    let (x, y) = (u.floor(), v.floor());
    let (fx, fy) = (u - x, v - y);
    let at = |dx: i64, dy: i64| {
        let x = (x as i64 + dx).rem_euclid(TEXTURE as i64) as usize;
        let y = (y as i64 + dy).rem_euclid(TEXTURE as i64) as usize;
        t[y * TEXTURE + x]
    };
    (at(0, 0) * (1.0 - fx) + at(1, 0) * fx) * (1.0 - fy)
        + (at(0, 1) * (1.0 - fx) + at(1, 1) * fx) * fy
}

fn shade(base: Rgb, k: f32) -> Rgb {
    base.map(|v| (f32::from(v) * k).clamp(0.0, 255.0) as u8)
}

/// A camera running over textured ground past spinning blocks, with sparks and a HUD.
fn game(c: &mut Canvas, tick: u32, ground: &[f32], detail: &[f32]) {
    let t = tick as f32 / 60.0;
    let yaw = (t * 0.9).sin() * 0.6;
    let (sin, cos) = yaw.sin_cos();
    let horizon = HEIGHT as f32 * 0.42 + (t * 9.0).sin() * 6.0;
    for y in 0..c.height {
        let below = y as f32 - horizon;
        for x in 0..c.width {
            let sx = (x as f32 - WIDTH as f32 / 2.0) / 900.0;
            let colour = if below > 1.0 {
                let depth = 260.0 / below;
                let (wx, wz) = (sx * depth, depth);
                let u = (wx * cos - wz * sin) * 40.0;
                let v = (wx * sin + wz * cos) * 40.0 + t * 260.0;
                let tile = ((u / 64.0).floor() + (v / 64.0).floor()) as i64 & 1;
                let base = if tile == 0 {
                    [130, 110, 70]
                } else {
                    [70, 120, 60]
                };
                let fog = (1.0 - depth / 80.0).clamp(0.25, 1.0);
                shade(base, (0.45 + sample(ground, u * 2.0, v * 2.0) * 1.1) * fog)
            } else {
                let cloud = sample(
                    detail,
                    (sx + yaw) * 420.0 + t * 8.0,
                    y as f32 * 0.9 + x as f32 * 0.02,
                );
                let k = ((cloud - 0.5) * 2.0).clamp(0.0, 1.0);
                let up = y as f32 / horizon.max(1.0);
                [
                    (60.0 + 100.0 * up + 90.0 * k) as u8,
                    (110.0 + 80.0 * up + 60.0 * k) as u8,
                    (200.0 + 20.0 * up + 30.0 * k) as u8,
                ]
            };
            c.put(x as i32, y as i32, colour);
        }
    }
    for block in (0..9u64).rev() {
        let depth = 1.2 + (block as f32 * 1.7 - t * 2.4).rem_euclid(14.0);
        let cx = WIDTH as f32 / 2.0 + ((unit(block) - 0.5) * 9.0 + yaw * depth) * 420.0 / depth;
        let cy = horizon + 180.0 / depth;
        let half = (170.0 / depth).min(220.0);
        let (s, co) = (t * (1.0 + unit(block + 7) * 2.0) + unit(block + 3) * 6.0).sin_cos();
        let tint = hash(block + 500).to_le_bytes();
        let reach = (half * 1.5) as i32;
        for dy in -reach..=reach {
            for dx in -reach..=reach {
                let u = (dx as f32 * co + dy as f32 * s) / half;
                let v = (dy as f32 * co - dx as f32 * s) / half;
                if u.abs() <= 1.0 && v.abs() <= 1.0 {
                    let n = sample(ground, u * 90.0 + block as f32 * 70.0, v * 90.0);
                    let edge = if u.abs().max(v.abs()) > 0.9 { 0.5 } else { 1.0 };
                    let colour = shade([tint[0], tint[1], tint[2]], (0.3 + n * 1.4) * edge);
                    c.put(cx as i32 + dx, cy as i32 + dy, colour);
                }
            }
        }
    }
    for p in 0..700u64 {
        let age = (t + unit(p) * 1.5).rem_euclid(1.5);
        let life = ((t + unit(p) * 1.5) / 1.5) as u64;
        let a = unit(p * 977 + life) * std::f32::consts::TAU;
        let speed = 100.0 + unit(p * 131 + life) * 420.0;
        let x = 960.0 + a.cos() * speed * age;
        let y = 600.0 + a.sin() * speed * age * 0.6 + 260.0 * age * age;
        let colour = [255, (220.0 - age * 120.0) as u8, 60];
        for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1), (2, 1), (1, 2)] {
            c.blend(x as i32 + dx, y as i32 + dy, colour, 1.0 - age / 1.6);
        }
    }
    c.rect(40, 1000, 420, 26, [20, 20, 20]);
    c.rect(44, 1004, 300 - (tick as i32 % 120), 18, [200, 40, 40]);
    words(
        c,
        40,
        40,
        4000 + u64::from(tick / 20),
        50,
        &[[255, 255, 255]],
    );
}

/// Dim, slowly moving glows under film grain: where banding and blocking show.
fn dark(c: &mut Canvas, tick: u32) {
    let t = tick as f32 / 60.0;
    let glows = [
        (500.0 + 120.0 * t, 400.0, 900.0, [34.0, 22.0, 52.0]),
        (1500.0 - 90.0 * t, 700.0, 800.0, [10.0, 34.0, 40.0]),
        (1000.0, 100.0 + 70.0 * t, 700.0, [30.0, 20.0, 10.0]),
    ];
    for y in 0..c.height {
        for x in 0..c.width {
            let mut rgb = [6.0f32, 6.0, 9.0];
            for &(gx, gy, radius, colour) in &glows {
                let d2 = (x as f32 - gx).powi(2) + (y as f32 - gy).powi(2);
                let k = (1.0 - d2 / (radius * radius)).max(0.0);
                for (v, c) in rgb.iter_mut().zip(colour) {
                    *v += c * k * k;
                }
            }
            let h = hash((u64::from(tick) << 32) | (y * WIDTH + x) as u64);
            let grain = ((h & 0xff) as f32 + ((h >> 8) & 0xff) as f32 - 255.0) / 255.0 * 2.5;
            c.put(
                x as i32,
                y as i32,
                rgb.map(|v| (v + grain).round().clamp(0.0, 255.0) as u8),
            );
        }
    }
}

/// The whole screen panning, turning and zooming fast over a detailed map.
fn fast(c: &mut Canvas, tick: u32, ground: &[f32], detail: &[f32]) {
    let t = tick as f32 / 60.0;
    let (sin, cos) = (t * 0.7).sin().mul_add(0.5, 0.0).sin_cos();
    let zoom = 1.0 + 0.25 * (t * 2.0).sin();
    let (ox, oy) = (t * 1900.0, (t * 2.3).sin() * 500.0);
    for y in 0..c.height {
        let dy = (y as f32 - HEIGHT as f32 / 2.0) * zoom;
        for x in 0..c.width {
            let dx = (x as f32 - WIDTH as f32 / 2.0) * zoom;
            let u = dx * cos - dy * sin + ox;
            let v = dx * sin + dy * cos + oy;
            let cell =
                hash(((u / 96.0).floor() as i64 as u64) << 32 ^ (v / 96.0).floor() as i64 as u64)
                    .to_le_bytes();
            let road = u.rem_euclid(384.0) < 14.0 || v.rem_euclid(288.0) < 10.0;
            let n = sample(ground, u * 0.5, v * 0.5) * 0.8 + sample(detail, u, v) * 0.5;
            let colour = if road {
                shade([230, 225, 200], 0.7 + n * 0.3)
            } else {
                shade(
                    [cell[0] / 2 + 60, cell[1] / 2 + 60, cell[2] / 2 + 60],
                    0.35 + n,
                )
            };
            c.put(x as i32, y as i32, colour);
        }
    }
}

/// Hand-held camera footage of something like foliage and stone: soft shapes, fine texture and
/// sensor grain, none of it aligned to the pixel grid.
fn photo(c: &mut Canvas, tick: u32, ground: &[f32], detail: &[f32]) {
    let t = tick as f32 / 60.0;
    let ox = 45.0 * t + 6.0 * (t * 3.1).sin();
    let oy = 14.0 * (t * 0.8).sin() + 3.0 * (t * 5.3).sin();
    let zoom = 1.0 + 0.08 * (t * 0.5).sin();
    for y in 0..c.height {
        let v = (y as f32 - HEIGHT as f32 / 2.0) / zoom + oy;
        for x in 0..c.width {
            let u = (x as f32 - WIDTH as f32 / 2.0) / zoom + ox;
            let soft = sample(ground, u * 0.11, v * 0.11);
            let mid = sample(detail, u * 0.55 + 31.0, v * 0.55);
            let fine = sample(ground, u * 1.9 + 100.0, v * 1.9);
            let warmth = ((soft - 0.56) * 2.5 + 0.5).clamp(0.0, 1.0);
            let light = 0.75 + (mid - 0.56) * 1.1 + (fine - 0.56) * 0.8;
            let h = hash((u64::from(tick) << 32) | (y * WIDTH + x) as u64);
            let noise = |shift: u32| {
                let pair = ((h >> shift) & 0xff) + ((h >> (shift + 8)) & 0xff);
                (pair as f32 - 255.0) / 255.0
            };
            let grain = noise(0) * 6.0;
            let mut rgb = [0; 3];
            for (k, (cool, warm)) in [(70.0, 196.0), (104.0, 158.0), (82.0, 108.0)]
                .into_iter()
                .enumerate()
            {
                let base: f32 = cool + (warm - cool) * warmth;
                let chroma = noise(16 + k as u32 * 16) * 2.0;
                rgb[k] = (base * light + grain + chroma).clamp(0.0, 255.0) as u8;
            }
            c.put(x as i32, y as i32, rgb);
        }
    }
}

pub const NAMES: [&str; 6] = ["text", "desktop", "game", "dark", "motion", "photo"];

pub struct Scenes {
    ground: Vec<f32>,
    detail: Vec<f32>,
}

impl Scenes {
    pub fn new() -> Self {
        Self {
            ground: noise_texture(11),
            detail: noise_texture(977),
        }
    }

    pub fn draw(&self, name: &str, tick: u32, canvas: &mut Canvas) {
        match name {
            "text" => ide(canvas, tick),
            "desktop" => desktop(canvas, tick),
            "game" => game(canvas, tick, &self.ground, &self.detail),
            "dark" => dark(canvas, tick),
            "photo" => photo(canvas, tick, &self.ground, &self.detail),
            _ => fast(canvas, tick, &self.ground, &self.detail),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_depends_only_on_its_tick() {
        let (first, scenes) = (Scenes::new(), Scenes::new());
        for name in NAMES {
            let (mut a, mut b) = (Canvas::cropped(320, 180), Canvas::cropped(320, 180));
            first.draw(name, 75, &mut a);
            scenes.draw(name, 3, &mut b);
            scenes.draw(name, 75, &mut b);
            assert!(a.bgra == b.bgra, "{name}");
        }
    }
}
