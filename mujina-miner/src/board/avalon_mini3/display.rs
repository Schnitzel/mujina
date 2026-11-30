//! The Mini 3's 22 x 13 WS2812 LED matrix.
//!
//! `/dev/ws2812` (I2S + DMA) takes one write of 286 pixels, 3 bytes each in
//! green, red, blue order. The stock firmware wires it as FastLED_NeoMatrix
//! type 3 (bottom-right first, rows, progressive): pixel (x, y), counted from
//! the top left, is index (12 − y) · 22 + (21 − x).
//!
//! Instead of the stock scrolling text, each page shows one value in large
//! 5 x 9 digits with a small unit, colour-coded, and a status row.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};

pub const W: usize = 22;
pub const H: usize = 13;
pub const DEVICE: &str = "/dev/ws2812";

pub type Rgb = (u8, u8, u8);

pub const WHITE: Rgb = (255, 255, 255);
pub const DIM: Rgb = (110, 140, 170);
pub const GREEN: Rgb = (80, 230, 120);
pub const AMBER: Rgb = (255, 170, 40);
pub const ORANGE: Rgb = (255, 110, 20);
pub const RED: Rgb = (255, 40, 40);
pub const BLUE: Rgb = (60, 150, 255);
const DARK: Rgb = (40, 40, 40);

const BIG: [(char, [&str; 9]); 11] = [
    (
        '0',
        [
            ".###.", "##.##", "##.##", "##.##", "##.##", "##.##", "##.##", "##.##", ".###.",
        ],
    ),
    (
        '1',
        [
            "..##.", ".###.", "####.", "..##.", "..##.", "..##.", "..##.", "..##.", "#####",
        ],
    ),
    (
        '2',
        [
            ".###.", "##.##", "...##", "...##", "..##.", ".##..", "##...", "##...", "#####",
        ],
    ),
    (
        '3',
        [
            ".###.", "##.##", "...##", "...##", "..##.", "...##", "...##", "##.##", ".###.",
        ],
    ),
    (
        '4',
        [
            "...##", "..###", ".####", "##.##", "##.##", "#####", "...##", "...##", "...##",
        ],
    ),
    (
        '5',
        [
            "#####", "##...", "##...", "####.", "...##", "...##", "...##", "##.##", ".###.",
        ],
    ),
    (
        '6',
        [
            ".###.", "##.##", "##...", "####.", "##.##", "##.##", "##.##", "##.##", ".###.",
        ],
    ),
    (
        '7',
        [
            "#####", "...##", "...##", "..##.", "..##.", ".##..", ".##..", ".##..", ".##..",
        ],
    ),
    (
        '8',
        [
            ".###.", "##.##", "##.##", "##.##", ".###.", "##.##", "##.##", "##.##", ".###.",
        ],
    ),
    (
        '9',
        [
            ".###.", "##.##", "##.##", "##.##", ".####", "...##", "...##", "##.##", ".###.",
        ],
    ),
    (
        '-',
        [
            ".....", ".....", ".....", ".....", "#####", ".....", ".....", ".....", ".....",
        ],
    ),
];

const SMALL: &[(char, &[&str])] = &[
    ('0', &["###", "#.#", "#.#", "#.#", "###"]),
    ('1', &[".#.", "##.", ".#.", ".#.", "###"]),
    ('2', &["###", "..#", "###", "#..", "###"]),
    ('3', &["###", "..#", ".##", "..#", "###"]),
    ('4', &["#.#", "#.#", "###", "..#", "..#"]),
    ('5', &["###", "#..", "###", "..#", "###"]),
    ('6', &["###", "#..", "###", "#.#", "###"]),
    ('7', &["###", "..#", "..#", ".#.", ".#."]),
    ('8', &["###", "#.#", "###", "#.#", "###"]),
    ('9', &["###", "#.#", "###", "..#", "###"]),
    ('A', &[".#.", "#.#", "###", "#.#", "#.#"]),
    ('B', &["##.", "#.#", "##.", "#.#", "##."]),
    ('C', &[".##", "#..", "#..", "#..", ".##"]),
    ('D', &["##.", "#.#", "#.#", "#.#", "##."]),
    ('E', &["###", "#..", "##.", "#..", "###"]),
    ('F', &["###", "#..", "##.", "#..", "#.."]),
    ('G', &[".##", "#..", "#.#", "#.#", ".##"]),
    ('H', &["#.#", "#.#", "###", "#.#", "#.#"]),
    ('I', &["###", ".#.", ".#.", ".#.", "###"]),
    ('K', &["#.#", "#.#", "##.", "#.#", "#.#"]),
    ('L', &["#..", "#..", "#..", "#..", "###"]),
    ('M', &["#...#", "##.##", "#.#.#", "#...#", "#...#"]),
    ('N', &["#..#", "##.#", "#.##", "#..#", "#..#"]),
    ('O', &[".#.", "#.#", "#.#", "#.#", ".#."]),
    ('P', &["##.", "#.#", "##.", "#..", "#.."]),
    ('R', &["##.", "#.#", "##.", "#.#", "#.#"]),
    ('S', &[".##", "#..", ".#.", "..#", "##."]),
    ('T', &["###", ".#.", ".#.", ".#.", ".#."]),
    ('U', &["#.#", "#.#", "#.#", "#.#", "###"]),
    ('W', &["#...#", "#...#", "#.#.#", "#.#.#", ".#.#."]),
    ('X', &["#.#", "#.#", ".#.", "#.#", "#.#"]),
    ('Y', &["#.#", "#.#", ".#.", ".#.", ".#."]),
    ('.', &[".", ".", ".", ".", "#"]),
    ('-', &["...", "...", "###", "...", "..."]),
    (' ', &[".", ".", ".", ".", "."]),
    ('/', &["..#", "..#", ".#.", "#..", "#.."]),
    ('°', &["##", "##"]),
    ('^', &[".#.", "###"]),
    ('v', &["###", ".#."]),
    ('>', &["#..", "##.", "###", "##.", "#.."]),
    // icons: chip, house, target (setpoint)
    ('c', &["#.#.#", ".###.", "#####", ".###.", "#.#.#"]),
    ('h', &["..#..", ".###.", "#####", ".#.#.", ".###."]),
    ('t', &[".###.", "#...#", "#.#.#", "#...#", ".###."]),
];

/// One frame, `None` = off.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Frame(pub [[Option<Rgb>; W]; H]);

impl Default for Frame {
    fn default() -> Self {
        Self([[None; W]; H])
    }
}

impl Frame {
    pub fn set(&mut self, x: i32, y: i32, c: Rgb) {
        if (0..W as i32).contains(&x) && (0..H as i32).contains(&y) {
            self.0[y as usize][x as usize] = Some(c);
        }
    }

    fn glyph(&mut self, rows: &[&str], x: i32, y: i32, c: Rgb) -> i32 {
        for (dy, row) in rows.iter().enumerate() {
            for (dx, ch) in row.chars().enumerate() {
                if ch == '#' {
                    self.set(x + dx as i32, y + dy as i32, c);
                }
            }
        }
        x + rows.first().map_or(0, |r| r.len() as i32) + 1
    }

    /// Large digits ('0'..'9', '-'); returns the next x.
    pub fn big(&mut self, s: &str, mut x: i32, y: i32, c: Rgb) -> i32 {
        for ch in s.chars() {
            if let Some((_, g)) = BIG.iter().find(|(k, _)| *k == ch) {
                x = self.glyph(g, x, y, c);
            }
        }
        x
    }

    /// Small 3x5 text; returns the next x.
    pub fn small(&mut self, s: &str, mut x: i32, y: i32, c: Rgb) -> i32 {
        for ch in s.chars() {
            if let Some((_, g)) = SMALL.iter().find(|(k, _)| *k == ch) {
                x = self.glyph(g, x, y, c);
            }
        }
        x
    }

    /// Bottom-row bar filled to `frac`.
    pub fn bar(&mut self, frac: f32, c: Rgb) {
        let n = (frac.clamp(0.0, 1.0) * W as f32).round() as usize;
        for x in 0..W {
            self.set(x as i32, 12, if x < n { c } else { DARK });
        }
    }

    /// Bottom-row page dots.
    pub fn dots(&mut self, n: usize, i: usize) {
        let x0 = (W as i32 - (2 * n as i32 - 1)) / 2;
        for k in 0..n {
            self.set(
                x0 + 2 * k as i32,
                12,
                if k == i { WHITE } else { (60, 60, 60) },
            );
        }
    }

    /// Bytes for `/dev/ws2812` (GRB, stock pixel order) at `brightness` 0..255.
    pub fn to_wire(&self, brightness: u8) -> Vec<u8> {
        let mut out = vec![0u8; W * H * 3];
        let scale = |v: u8| ((v as u16 * brightness as u16) / 255) as u8;
        for (y, row) in self.0.iter().enumerate() {
            for (x, px) in row.iter().enumerate() {
                if let Some((r, g, b)) = px {
                    let i = ((H - 1 - y) * W + (W - 1 - x)) * 3;
                    out[i] = scale(*g);
                    out[i + 1] = scale(*r);
                    out[i + 2] = scale(*b);
                }
            }
        }
        out
    }
}

/// The LED matrix device.
pub struct Matrix(File);

impl Matrix {
    pub fn open() -> io::Result<Self> {
        Ok(Self(OpenOptions::new().write(true).open(DEVICE)?))
    }

    pub fn show(&mut self, f: &Frame, brightness: u8) -> io::Result<()> {
        self.0.write_all(&f.to_wire(brightness))
    }
}

// ------------------------------------------------------------------ pages

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Hashrate,
    Power,
    ChipTemp,
    Room,
    /// Heater target.
    Target,
}

/// Page order per mode.
pub fn pages(heater: bool) -> &'static [Page] {
    if heater {
        &[
            Page::Room,
            Page::Target,
            Page::Hashrate,
            Page::Power,
            Page::ChipTemp,
        ]
    } else {
        &[Page::Hashrate, Page::Power, Page::ChipTemp, Page::Room]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Powering up / ramping the chips.
    Starting,
    Running,
    /// Paused by the user.
    Paused,
    /// Heater: warm enough, chain stopped.
    Idle,
    /// Safety trip.
    Fault,
}

/// What the display shows.
#[derive(Debug, Clone)]
pub struct View {
    pub heater: bool,
    pub state: State,
    /// Trip code shown in the fault state (HOT, FAN, PWR, PSU).
    pub fault: &'static str,
    pub hashrate_ths: Option<f64>,
    pub power_w: Option<u16>,
    pub chip_c: Option<f32>,
    pub room_c: Option<f32>,
    pub target_c: f32,
    /// Heating output 0..1.
    pub output: f32,
    /// Ramp progress 0..1 while starting.
    pub progress: f32,
}

fn chip_colour(t: f32) -> Rgb {
    match t {
        t if t < 70.0 => GREEN,
        t if t < 85.0 => AMBER,
        _ => RED,
    }
}

fn digits(v: f64, max_digits: usize) -> String {
    let s = format!("{}", v.round().max(0.0) as u64);
    if s.len() > max_digits {
        "-".repeat(max_digits)
    } else {
        s
    }
}

/// Render a page (or the state overlay) into a frame. `blink` toggles about
/// twice a second.
#[cfg(test)]
pub fn render(v: &View, page: usize, blink: bool) -> Frame {
    render_at(v, page, blink, 0)
}

/// [`render`], with animations (the start screen's scrolling wordmark)
/// `scroll` steps along.
pub fn render_at(v: &View, page: usize, blink: bool, scroll: u32) -> Frame {
    let mut f = Frame::default();
    match v.state {
        State::Fault => {
            f.small("STOP", 3, 1, RED);
            f.small(v.fault, 5, 7, RED);
            if blink {
                f.bar(1.0, RED);
            }
            return f;
        }
        State::Paused => {
            f.small("PAUSE", 1, 4, AMBER);
            if blink {
                f.bar(1.0, AMBER);
            }
            return f;
        }
        State::Starting => {
            wordmark(&mut f, scroll);
            f.bar(v.progress, BLUE);
            return f;
        }
        State::Running | State::Idle => {}
    }
    let list = pages(v.heater);
    let page = list[page % list.len()];
    match page {
        Page::Hashrate => {
            let ths = v.hashrate_ths.filter(|_| v.state == State::Running);
            let s = ths.map_or("--".into(), |t| digits(t, 2));
            f.big(&s, 1, 1, WHITE);
            f.small("TH", 14, 1, DIM);
        }
        Page::Power => {
            let s = v.power_w.map_or("--".into(), |w| digits(w as f64, 3));
            let x = f.big(&s, 0, 1, AMBER);
            f.small("W", x.min(17), 5, DIM);
        }
        Page::ChipTemp => {
            let t = v.chip_c.filter(|_| v.state == State::Running);
            let c = t.map_or(WHITE, chip_colour);
            f.big(&t.map_or("--".into(), |t| digits(t as f64, 2)), 1, 1, c);
            f.small("°", 13, 1, c);
            f.small("C", 16, 1, c);
            f.small("c", 15, 7, DIM);
        }
        Page::Room => {
            let c = if !v.heater {
                WHITE
            } else if v.state == State::Running {
                ORANGE
            } else {
                BLUE
            };
            f.big(
                &v.room_c.map_or("--".into(), |t| digits(t as f64, 2)),
                1,
                1,
                c,
            );
            f.small("°", 13, 1, c);
            f.small("C", 16, 1, c);
            f.small("h", 15, 7, DIM);
            if v.heater {
                // The heating output replaces the page dots.
                f.bar(v.output, ORANGE);
                return f;
            }
        }
        Page::Target => {
            // One column further left than the other pages, so the tenth
            // and the icon both fit.
            big_tenths(&mut f, v.target_c, 0, AMBER);
            f.small("°", 16, 1, AMBER);
            f.small("C", 19, 1, AMBER);
            f.small("t", 17, 7, DIM);
        }
    }
    f.dots(
        list.len(),
        list.iter().position(|p| *p == page).unwrap_or(0),
    );
    f
}

/// The mujina wordmark (mujina.org), 63x12; it scrolls on the start screen.
const WORDMARK: [&str; 12] = [
    "................................###..###.......................",
    "...............................###..###........................",
    "...............................................................",
    "...###############.####...###..###..###..#########..##########.",
    "...###..####..###..###...####.####.####.####...###..###...####.",
    "..####..###..####.####...###..###..###..###...####.####...###..",
    "..###..####..###..###....###..###.####.####...###..##########..",
    ".####..###...###.####...####.###..###..###....###..###...####..",
    ".###...###..####.##########..###..###.####...####.###....###...",
    ".###..###...###..##########.####.###..###....###..###....###...",
    "............................##.................................",
    "...........................#...................................",
];
const WORDMARK_RED: Rgb = (230, 80, 75);
/// Blank columns between repeats of the scrolling wordmark.
const WORDMARK_GAP: i32 = 14;

/// The wordmark scrolled in from the right edge by `scroll` columns,
/// repeating.
fn wordmark(f: &mut Frame, scroll: u32) {
    let w = WORDMARK[0].len() as i32;
    let period = w + WORDMARK_GAP;
    let x0 = W as i32 - (scroll % period as u32) as i32;
    for start in [x0, x0 + period] {
        for (y, row) in WORDMARK.iter().enumerate() {
            for (x, ch) in row.chars().enumerate() {
                if ch == '#' {
                    f.set(start + x as i32, y as i32, WORDMARK_RED);
                }
            }
        }
    }
}

/// A temperature as large whole degrees and a small tenth ("21.5");
/// returns the next free column.
fn big_tenths(f: &mut Frame, t: f32, x: i32, c: Rgb) -> i32 {
    let t = (t * 10.0).round() / 10.0;
    let whole = t.trunc() as i32;
    let x = f.big(&format!("{whole}"), x, 1, c);
    let tenth = ((t - whole as f32) * 10.0).round() as i32;
    f.small(&format!(".{tenth}"), x, 5, c)
}

/// The target-temperature editor.
pub fn render_target(target: f32, blink: bool) -> Frame {
    let mut f = Frame::default();
    big_tenths(&mut f, target, 1, AMBER);
    f.small("^", 18, 1, WHITE);
    f.small("v", 18, 8, WHITE);
    if blink {
        for x in (0..W as i32).step_by(2) {
            f.set(x, 12, AMBER);
        }
    }
    f
}

/// A short message, e.g. after a mode switch.
pub fn render_message(line1: &str, line2: &str, c: Rgb) -> Frame {
    let mut f = Frame::default();
    f.small(line1, 1, 1, c);
    f.small(line2, 1, 7, c);
    f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_like_stock_neomatrix_type_3() {
        let mut f = Frame::default();
        f.set(21, 12, (1, 2, 3)); // bottom right = pixel 0
        f.set(0, 0, (4, 5, 6)); // top left = pixel 285
        let w = f.to_wire(255);
        assert_eq!(&w[0..3], &[2, 1, 3]); // GRB
        assert_eq!(&w[285 * 3..], &[5, 4, 6]);
        f.set(20, 12, (7, 8, 9)); // left of pixel 0 = pixel 1
        assert_eq!(&f.to_wire(255)[3..6], &[8, 7, 9]);
    }

    #[test]
    fn fonts_are_well_formed() {
        for (c, g) in BIG {
            assert!(g.iter().all(|r| r.len() == 5), "big {c}");
        }
        for &(c, g) in SMALL {
            let w = g[0].len();
            assert!(g.iter().all(|r| r.len() == w), "small {c}");
        }
    }

    #[test]
    fn texts_fit() {
        for t in ["STOP", "HOT", "PAUSE", "START", "HEAT", "MINE"] {
            let mut f = Frame::default();
            assert!(f.small(t, 1, 1, WHITE) <= W as i32 + 1, "{t} too wide");
        }
    }

    #[test]
    fn pages_render_within_bounds() {
        let v = View {
            heater: true,
            state: State::Running,
            fault: "HOT",
            hashrate_ths: Some(27.3),
            power_w: Some(482),
            chip_c: Some(59.0),
            room_c: Some(20.6),
            target_c: 21.5,
            output: 0.7,
            progress: 0.0,
        };
        for p in 0..pages(true).len() {
            let f = render(&v, p, true);
            assert!(f.0.iter().flatten().any(Option::is_some), "page {p} empty");
        }
        let f = render(&v, 0, true);
        assert_eq!(f.0[12][14], Some(ORANGE)); // 70 % output bar
        assert!(
            render_target(21.5, true)
                .0
                .iter()
                .flatten()
                .any(Option::is_some)
        );
        assert_eq!(digits(1234.0, 3), "---");
    }

    /// Write example frames as PPM images for the documentation:
    /// `MINI3_DISPLAY_DUMP=dir cargo test dump_frames -- --ignored`.
    #[test]
    #[ignore]
    fn dump_frames() {
        let dir = std::path::PathBuf::from(std::env::var("MINI3_DISPLAY_DUMP").unwrap());
        std::fs::create_dir_all(&dir).unwrap();
        let mining = View {
            heater: false,
            state: State::Running,
            fault: "HOT",
            hashrate_ths: Some(28.3),
            power_w: Some(483),
            chip_c: Some(59.0),
            room_c: Some(21.4),
            target_c: 21.5,
            output: 0.0,
            progress: 0.6,
        };
        let heater = View {
            heater: true,
            room_c: Some(20.6),
            output: 0.7,
            ..mining.clone()
        };
        let frames = [
            ("mining-hashrate", render(&mining, 0, false)),
            ("mining-power", render(&mining, 1, false)),
            ("mining-chip", render(&mining, 2, false)),
            ("mining-room", render(&mining, 3, false)),
            ("heater-room", render(&heater, 0, false)),
            ("heater-target-page", render(&heater, 1, false)),
            (
                "heater-idle",
                render(
                    &View {
                        state: State::Idle,
                        room_c: Some(22.1),
                        output: 0.0,
                        ..heater.clone()
                    },
                    0,
                    false,
                ),
            ),
            ("heater-target", render_target(21.5, true)),
            (
                "starting",
                // Scrolled in far enough to show "mu".
                render_at(
                    &View {
                        state: State::Starting,
                        ..mining.clone()
                    },
                    0,
                    false,
                    22,
                ),
            ),
            (
                "fault",
                render(
                    &View {
                        state: State::Fault,
                        ..mining.clone()
                    },
                    0,
                    true,
                ),
            ),
            ("mode-heat", render_message("HEAT", "MODE", ORANGE)),
        ];
        for (name, f) in frames {
            let mut ppm = format!("P3\n{W} {H}\n255\n");
            for row in f.0.iter() {
                for px in row {
                    let (r, g, b) = px.unwrap_or((0, 0, 0));
                    ppm.push_str(&format!("{r} {g} {b} "));
                }
                ppm.push('\n');
            }
            std::fs::write(dir.join(format!("{name}.ppm")), ppm).unwrap();
        }
    }
}
