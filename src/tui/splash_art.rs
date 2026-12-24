//! Splash designs, drawn as shapes on a sub-cell canvas.
//!
//! One terminal cell holds 2x2 canvas pixels, shown with quadrant blocks, so
//! slanted edges come out smooth. Outside a shape nothing is painted, so the
//! art sits on any terminal background.

use crate::tui::ascii_art::SplashInfo;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

type Rgb = (u8, u8, u8);

/// Which splash to draw. Chosen with `OPENSHIELD_SPLASH`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Design {
    /// Neon shield with a prompt on it, beside the wordmark.
    Neon,
    /// The brand mark in shaded steel, beside the wordmark.
    Steel,
    /// A synthwave sunset in a shield, above a chrome wordmark.
    Sunset,
    /// The previous splash.
    Classic,
}

impl Design {
    pub const ALL: [(&'static str, Design); 4] = [
        ("neon", Design::Neon),
        ("steel", Design::Steel),
        ("sunset", Design::Sunset),
        ("classic", Design::Classic),
    ];

    pub fn by_name(name: &str) -> Option<Self> {
        let name = name.trim().to_ascii_lowercase();
        Self::ALL.iter().find(|(n, _)| *n == name).map(|(_, d)| *d)
    }

    pub fn from_env() -> Self {
        std::env::var("OPENSHIELD_SPLASH")
            .ok()
            .and_then(|name| Self::by_name(&name))
            .unwrap_or(Design::Neon)
    }
}

/// What the terminal can show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    True,
    Ansi256,
    Mono,
}

impl Depth {
    pub fn from_env() -> Self {
        let var = |name: &str| std::env::var(name).unwrap_or_default();
        Self::detect(&var("NO_COLOR"), &var("COLORTERM"), &var("TERM"))
    }

    fn detect(no_color: &str, colorterm: &str, term: &str) -> Self {
        if !no_color.is_empty() || term == "dumb" {
            return Depth::Mono;
        }
        let known = ["ghostty", "kitty", "alacritty", "wezterm", "direct"];
        if matches!(colorterm, "truecolor" | "24bit") || known.iter().any(|k| term.contains(k)) {
            Depth::True
        } else {
            Depth::Ansi256
        }
    }

    fn fg(self, c: Rgb) -> String {
        match self {
            Depth::True => format!("\x1b[38;2;{};{};{}m", c.0, c.1, c.2),
            Depth::Ansi256 => format!("\x1b[38;5;{}m", ansi256(c)),
            Depth::Mono => String::new(),
        }
    }

    fn bg(self, c: Rgb) -> String {
        match self {
            Depth::True => format!("\x1b[48;2;{};{};{}m", c.0, c.1, c.2),
            Depth::Ansi256 => format!("\x1b[48;5;{}m", ansi256(c)),
            Depth::Mono => String::new(),
        }
    }

    fn reset(self) -> &'static str {
        if self == Depth::Mono { "" } else { "\x1b[0m" }
    }
}

/// Nearest entry of the 6x6x6 cube or the grey ramp.
fn ansi256(c: Rgb) -> u8 {
    const STEPS: [i32; 6] = [0, 95, 135, 175, 215, 255];
    let nearest = |v: u8| {
        (0..6)
            .min_by_key(|&i| (STEPS[i] - v as i32).abs())
            .unwrap_or(0)
    };
    let (r, g, b) = (nearest(c.0), nearest(c.1), nearest(c.2));
    let cube = (STEPS[r] as u8, STEPS[g] as u8, STEPS[b] as u8);
    let level = (c.0 as i32 + c.1 as i32 + c.2 as i32) / 3;
    let step = ((level - 8 + 5) / 10).clamp(0, 23);
    let grey = (8 + step * 10) as u8;
    if distance(c, (grey, grey, grey)) < distance(c, cube) {
        232 + step as u8
    } else {
        (16 + 36 * r + 6 * g + b) as u8
    }
}

fn distance(a: Rgb, b: Rgb) -> i32 {
    let d = |x: u8, y: u8| (x as i32 - y as i32).pow(2);
    d(a.0, b.0) + d(a.1, b.1) + d(a.2, b.2)
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

/// Color at `t` (0 to 1) along evenly spaced stops.
fn ramp(stops: &[Rgb], t: f32) -> Rgb {
    let last = stops.len() - 1;
    let at = t.clamp(0.0, 1.0) * last as f32;
    let i = (at as usize).min(last.saturating_sub(1));
    mix(stops[i], stops[(i + 1).min(last)], at - i as f32)
}

// ── Canvas ──────────────────────────────────────────────────────────────────

/// Quadrant block for a mask: 1 top left, 2 top right, 4 bottom left, 8
/// bottom right.
const QUADRANTS: [char; 16] = [
    ' ', '▘', '▝', '▀', '▖', '▌', '▞', '▛', '▗', '▚', '▐', '▜', '▄', '▙', '▟', '█',
];

struct Canvas {
    cols: usize,
    rows: usize,
    pixels: Vec<Option<Rgb>>,
}

impl Canvas {
    /// Fills a canvas. `paint` gets pixel centers in units of one cell width;
    /// a cell is one unit wide and two high.
    fn paint(cols: usize, rows: usize, paint: impl Fn(f32, f32) -> Option<Rgb>) -> Self {
        let pixels = (0..rows * 2)
            .flat_map(|y| (0..cols * 2).map(move |x| (x, y)))
            .map(|(x, y)| paint((x as f32 + 0.5) / 2.0, y as f32 + 0.5))
            .collect();
        Self { cols, rows, pixels }
    }

    fn cell(&self, col: usize, row: usize, depth: Depth) -> [Option<Rgb>; 4] {
        let at = |dx: usize, dy: usize| {
            let pixel = self.pixels[(row * 2 + dy) * self.cols * 2 + col * 2 + dx];
            // Without color only the bright parts are drawn, or a shield
            // would be one solid block.
            pixel.filter(|c| depth != Depth::Mono || c.0.max(c.1).max(c.2) > 110)
        };
        [at(0, 0), at(1, 0), at(0, 1), at(1, 1)]
    }

    fn lines(&self, depth: Depth) -> Vec<String> {
        (0..self.rows)
            .map(|row| {
                let mut line = String::new();
                let mut active = String::new();
                for col in 0..self.cols {
                    let (style, ch) = draw_cell(self.cell(col, row, depth), depth);
                    if style != active {
                        line.push_str(depth.reset());
                        line.push_str(&style);
                        active = style;
                    }
                    line.push(ch);
                }
                line.push_str(depth.reset());
                line
            })
            .collect()
    }
}

/// The block and colors that come closest to four pixels.
fn draw_cell(cell: [Option<Rgb>; 4], depth: Depth) -> (String, char) {
    let average = |mask: usize| -> Option<Rgb> {
        let picked: Vec<Rgb> = (0..4)
            .filter(|i| mask & (1 << i) != 0)
            .filter_map(|i| cell[i])
            .collect();
        let n = picked.len() as u32;
        let sum = |f: fn(&Rgb) -> u8| picked.iter().map(|c| f(c) as u32).sum::<u32>();
        (n > 0).then(|| {
            let channel = |f: fn(&Rgb) -> u8| (sum(f) / n) as u8;
            (channel(|c| c.0), channel(|c| c.1), channel(|c| c.2))
        })
    };
    let filled = (0..4).fold(0, |m, i| m | (usize::from(cell[i].is_some()) << i));
    let Some(whole) = average(filled) else {
        return (String::new(), ' ');
    };
    if filled != 15 || depth == Depth::Mono {
        return (depth.fg(whole), QUADRANTS[filled]);
    }
    let error = |mask: usize| -> i32 {
        let (Some(a), Some(b)) = (average(mask), average(15 ^ mask)) else {
            return i32::MAX;
        };
        (0..4)
            .filter_map(|i| cell[i].map(|c| distance(c, if mask & (1 << i) != 0 { a } else { b })))
            .sum()
    };
    let flat: i32 = cell.iter().flatten().map(|c| distance(*c, whole)).sum();
    let best = (1..15).min_by_key(|&m| error(m)).unwrap_or(3);
    match (average(best), average(15 ^ best)) {
        (Some(a), Some(b)) if flat > 40 => (depth.fg(a) + &depth.bg(b), QUADRANTS[best]),
        _ => (depth.fg(whole), '█'),
    }
}

// ── Shapes ──────────────────────────────────────────────────────────────────

/// Outline of a heater shield `w` by `h` units, clockwise from the top left.
fn shield_outline(w: f32, h: f32) -> Vec<(f32, f32)> {
    const STEPS: usize = 24;
    let shoulder = h * 0.40;
    let side = |i: usize| {
        let t = i as f32 / STEPS as f32;
        let half = w / 2.0 * (1.0 - t.powf(2.1)).max(0.0).powf(0.86);
        (half, shoulder + (h - shoulder) * t)
    };
    let mut points = vec![(0.0, 0.0), (w, 0.0)];
    points.extend((0..=STEPS).map(side).map(|(half, y)| (w / 2.0 + half, y)));
    points.extend(
        (0..STEPS)
            .rev()
            .map(side)
            .map(|(half, y)| (w / 2.0 - half, y)),
    );
    points
}

/// Distance from the outline to a point: positive inside, negative outside.
fn depth_inside(outline: &[(f32, f32)], x: f32, y: f32) -> f32 {
    let mut inside = false;
    let mut nearest = f32::MAX;
    for (i, &(ax, ay)) in outline.iter().enumerate() {
        let (bx, by) = outline[(i + 1) % outline.len()];
        if (ay > y) != (by > y) && x < (bx - ax) * (y - ay) / (by - ay) + ax {
            inside = !inside;
        }
        nearest = nearest.min(segment_distance((ax, ay), (bx, by), x, y));
    }
    if inside { nearest } else { -nearest }
}

fn segment_distance(a: (f32, f32), b: (f32, f32), x: f32, y: f32) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let length = (dx * dx + dy * dy).max(f32::EPSILON);
    let t = (((x - a.0) * dx + (y - a.1) * dy) / length).clamp(0.0, 1.0);
    (x - a.0 - t * dx).hypot(y - a.1 - t * dy)
}

// ── Palettes ────────────────────────────────────────────────────────────────

const PINK: Rgb = (255, 43, 214);
const ROSE: Rgb = (255, 126, 219);
const VIOLET: Rgb = (168, 85, 247);
const CYAN: Rgb = (0, 240, 255);
const ICE: Rgb = (190, 250, 255);
const LAVENDER: Rgb = (233, 221, 255);
const DUSK: Rgb = (150, 122, 200);
const SUN: Rgb = (255, 225, 77);
const ORANGE: Rgb = (255, 122, 89);

// docs/brand/tokens.css
const BONE: Rgb = (228, 222, 210);
const STEEL: Rgb = (154, 160, 168);
const EDGE: Rgb = (52, 52, 63);
const BLOOD: Rgb = (193, 18, 31);
const BLOOD_HI: Rgb = (224, 48, 60);

/// Colors of the text around the art.
struct Palette {
    label: Rgb,
    value: Rgb,
    dim: Rgb,
    accent: Rgb,
}

impl Design {
    fn palette(self) -> Palette {
        match self {
            Design::Steel | Design::Classic => Palette {
                label: STEEL,
                value: BONE,
                dim: STEEL,
                accent: BLOOD_HI,
            },
            Design::Neon => Palette {
                label: VIOLET,
                value: LAVENDER,
                dim: DUSK,
                accent: CYAN,
            },
            Design::Sunset => Palette {
                label: PINK,
                value: LAVENDER,
                dim: DUSK,
                accent: SUN,
            },
        }
    }

    /// Color of the wordmark at (`x`, `y`), both 0 to 1.
    fn wordmark_color(self, x: f32, y: f32) -> Rgb {
        match self {
            Design::Steel | Design::Classic => ramp(
                &[(250, 247, 240), BONE, (176, 178, 182), (112, 117, 126)],
                y,
            ),
            Design::Neon => mix(ramp(&[CYAN, VIOLET, PINK], x), LAVENDER, 0.35 * (1.0 - y)),
            // Chrome: sky above a bright horizon, ground below it.
            Design::Sunset if y < 0.5 => ramp(&[(92, 60, 220), CYAN, (240, 253, 255)], y * 2.0),
            Design::Sunset => ramp(&[(150, 20, 140), PINK, (255, 190, 170)], y * 2.0 - 1.0),
        }
    }
}

// ── Art ─────────────────────────────────────────────────────────────────────

const WORD: &str = "OPENSHIELD";
/// Glyphs are 12x10 pixels (`I` is 4 wide) with 2 between them. Upright edges
/// fall on cell borders, so every row of pixels keeps its own color.
const GLYPH_HEIGHT: usize = 10;
const WORDMARK_COLS: usize = 65;

fn glyph_width(ch: char) -> usize {
    if ch == 'I' { 4 } else { 12 }
}

fn glyph_pixel(ch: char, x: usize, y: usize) -> bool {
    let (left, right) = (x < 4, x >= 8);
    let (top, middle, bottom) = (y < 2, (4..6).contains(&y), y >= 8);
    let cut_left = |row: usize| x < 2 && y == row;
    let cut_right = |row: usize| x >= 10 && y == row;
    match ch {
        'O' => {
            (left || right || top || bottom)
                && !(cut_left(0) || cut_right(0) || cut_left(9) || cut_right(9))
        }
        'P' => (left || (y < 6 && (top || middle || right))) && !(cut_right(0) || cut_right(5)),
        'E' => left || top || bottom || (middle && x < 10),
        'N' => left || right || (x < 6 && (1..6).contains(&y)) || (x >= 6 && (4..9).contains(&y)),
        'S' => {
            (top || middle || bottom || (left && y < 6) || (right && y >= 4))
                && !(cut_left(0) || cut_left(5) || cut_right(4) || cut_right(9))
        }
        'H' => left || right || middle,
        'I' => true,
        'L' => left || bottom,
        'D' => (left || right || top || bottom) && !(cut_right(0) || cut_right(9)),
        _ => false,
    }
}

fn wordmark(design: Design, depth: Depth) -> Vec<String> {
    let art = Canvas::paint(WORDMARK_COLS, GLYPH_HEIGHT / 2, |x, y| {
        let (mut px, py) = ((x * 2.0) as usize, y as usize);
        for ch in WORD.chars() {
            let width = glyph_width(ch);
            if px < width {
                return glyph_pixel(ch, px, py).then(|| {
                    design.wordmark_color(
                        x / WORDMARK_COLS as f32,
                        py as f32 / (GLYPH_HEIGHT - 1) as f32,
                    )
                });
            }
            px = px.checked_sub(width + 2)?;
        }
        None
    });
    art.lines(depth)
}

/// The shield of a design, `cols` by `rows` cells.
fn shield(design: Design, cols: usize, rows: usize, depth: Depth) -> Vec<String> {
    let (w, h) = (cols as f32, rows as f32 * 2.0);
    let outline = shield_outline(w, h);
    Canvas::paint(cols, rows, |x, y| {
        let inset = depth_inside(&outline, x, y);
        if inset < 0.0 {
            return None;
        }
        Some(match design {
            Design::Neon => neon_shield(x / w, y / h, x - w / 2.0, y, inset, w),
            Design::Sunset => sunset_shield(x / w, y / h, x - w / 2.0, y, inset, w),
            _ => steel_shield(x / w, y / h, x - w / 2.0, y, inset, w),
        })
    })
    .lines(depth)
}

fn neon_shield(u: f32, v: f32, from_center: f32, y: f32, inset: f32, w: f32) -> Rgb {
    let glow = ramp(&[CYAN, VIOLET, PINK], (u + v) / 2.0);
    let field = mix((38, 14, 70), (20, 6, 42), v);
    if inset < 1.1 {
        return glow;
    }
    // A prompt: chevron and cursor.
    let (cx, cy) = (from_center + w * 0.02, w * 0.46);
    let (reach, rise) = (w * 0.17, w * 0.19);
    let tip = (0.0, cy);
    let tail = -reach - w * 0.04;
    let chevron = segment_distance((tail, cy - rise), tip, cx, y).min(segment_distance(
        (tail, cy + rise),
        tip,
        cx,
        y,
    ));
    let cursor =
        (w * 0.05..w * 0.27).contains(&cx) && (cy + rise - 1.0..cy + rise + 1.0).contains(&y);
    if chevron < 1.25 {
        return mix(ICE, CYAN, (y - cy + rise) / (2.0 * rise));
    }
    if cursor {
        return ROSE;
    }
    // Light falls off from the rim.
    mix(mix(glow, field, 0.55), field, (inset - 1.1) / 2.6)
}

fn steel_shield(u: f32, v: f32, from_center: f32, y: f32, inset: f32, w: f32) -> Rgb {
    if inset < 1.2 {
        // Light from the top left.
        return ramp(&[(236, 238, 240), STEEL, (84, 89, 98)], u * 0.45 + v * 0.55);
    }
    if inset < 2.2 {
        return EDGE;
    }
    let (arm, reach, cy) = (w * 0.085, w * 0.27, w * 0.45);
    let (dx, dy) = (from_center.abs(), (y - cy).abs());
    if (dx < arm && dy < reach) || (dy < arm && dx < reach) {
        return ramp(
            &[BLOOD_HI, BLOOD, (128, 10, 20)],
            (y - cy + reach) / (2.0 * reach),
        );
    }
    // The left half catches a little more light than the right.
    let plate = if from_center < 0.0 {
        (40, 40, 50)
    } else {
        (28, 28, 36)
    };
    mix(plate, (18, 18, 24), v)
}

/// A sunset over a grid, framed by a shield.
fn sunset_shield(u: f32, v: f32, from_center: f32, y: f32, inset: f32, w: f32) -> Rgb {
    if inset < 1.1 {
        return ramp(&[CYAN, VIOLET, PINK], v);
    }
    let horizon = (w * 0.62).round();
    if y > horizon {
        // Lanes run to the vanishing point; rungs get closer toward it.
        let below = y - horizon;
        let lane = (from_center / (0.22 + below * 0.13)).rem_euclid(4.0);
        let rung = [0.5, 2.5, 5.5, 9.5].iter().any(|r| (below - r).abs() < 0.5);
        let floor = (26, 8, 54);
        return if rung || lane.min(4.0 - lane) < 0.55 {
            mix(PINK, VIOLET, below / (w * 0.4))
        } else {
            floor
        };
    }
    let radius = w * 0.29;
    let center = horizon - radius * 0.72;
    let from_top = y - (center - radius);
    let slit = [0.5, 3.5, 6.5]
        .iter()
        .any(|s| (horizon - y - s).abs() < 0.5);
    if from_center.hypot(y - center) < radius && !slit {
        return ramp(&[SUN, ORANGE, PINK], from_top / (radius * 1.72));
    }
    let sky = ramp(&[(24, 8, 58), (66, 20, 112), (128, 34, 140)], y / horizon);
    mix(sky, (24, 8, 58), (u - 0.5).abs() * 0.8)
}

/// The horizon under the wordmark: a line that fades at both ends.
fn horizon(cols: usize, depth: Depth) -> String {
    let spans: Vec<Span> = (0..cols)
        .map(|x| {
            let edge = (x as f32 / (cols - 1) as f32 - 0.5).abs() * 2.0;
            ("▀".to_string(), mix(ROSE, (74, 32, 130), edge * edge))
        })
        .collect();
    render(&spans, depth)
}

// ── Text ────────────────────────────────────────────────────────────────────

/// Text with its color. Keeps widths countable until the end.
type Span = (String, Rgb);

fn render(spans: &[Span], depth: Depth) -> String {
    spans
        .iter()
        .map(|(text, color)| format!("{}{text}{}", depth.fg(*color), depth.reset()))
        .collect()
}

/// Control characters would break the layout.
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

fn keep_start(text: &str, max: usize) -> String {
    if text.width() <= max {
        return text.to_string();
    }
    let mut out = String::new();
    for ch in text.chars() {
        if out.width() + ch.width().unwrap_or(0) + 1 > max {
            break;
        }
        out.push(ch);
    }
    if max > 0 {
        out.push('…');
    }
    out
}

/// Like `keep_start`, for paths: the end says the most.
fn keep_end(text: &str, max: usize) -> String {
    if text.width() <= max {
        return text.to_string();
    }
    let reversed: String = text.chars().rev().collect();
    keep_start(&reversed, max).chars().rev().collect()
}

fn short_directory(directory: &str, home: &str) -> String {
    match directory.strip_prefix(home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
            format!("~{rest}")
        }
        _ => directory.to_string(),
    }
}

fn info_rows(info: &SplashInfo, palette: &Palette, width: usize, depth: Depth) -> Vec<String> {
    const LABEL: usize = 8;
    let room = width.saturating_sub(LABEL);
    let home = std::env::var("HOME").unwrap_or_default();
    let branch = match info.branch.as_str() {
        "" | "n/a" => String::new(),
        branch => format!("  on {}", keep_start(&clean(branch), room / 3)),
    };
    let directory = clean(&short_directory(&info.directory, &home));
    let session: String = info.session.chars().take(8).collect();
    let rows = [
        (
            "model",
            clean(&info.model),
            format!("  via {}", clean(&info.provider)),
        ),
        (
            "folder",
            keep_end(&directory, room.saturating_sub(branch.width())),
            branch,
        ),
        (
            "mode",
            clean(&info.permissions),
            format!("  session {}", clean(&session)),
        ),
        (
            "build",
            env!("OS_GIT_HASH").to_string(),
            format!("  {}", env!("OS_BUILD_DATE")),
        ),
    ];
    rows.into_iter()
        .map(|(label, value, note)| {
            let value = keep_start(&value, room);
            let note = keep_start(&note, room.saturating_sub(value.width()));
            let label = keep_start(&format!("{label:<LABEL$}"), width);
            render(
                &[
                    (label, palette.label),
                    (value, palette.value),
                    (note, palette.dim),
                ],
                depth,
            )
        })
        .collect()
}

/// Key hints in columns, as many as fit.
fn hint_rows(palette: &Palette, width: usize, depth: Depth) -> Vec<String> {
    const HINTS: [(&str, &str); 4] = [
        ("/help", "commands"),
        ("/resume latest", "carry on"),
        ("Tab", "complete"),
        ("Shift+Enter", "new line"),
    ];
    const COLUMN: usize = 23;
    HINTS
        .chunks((width / COLUMN).clamp(1, 2))
        .map(|row| {
            let mut spans: Vec<Span> = Vec::new();
            for (i, (key, what)) in row.iter().enumerate() {
                let key = keep_start(key, width);
                let what = keep_start(&format!(" {what}"), width.saturating_sub(key.width()));
                let used = key.width() + what.width();
                spans.push((key, palette.accent));
                spans.push((what, palette.dim));
                if i + 1 < row.len() {
                    spans.push((" ".repeat(COLUMN.saturating_sub(used)), palette.dim));
                }
            }
            render(&spans, depth)
        })
        .collect()
}

/// Tagline and version, as wide as the wordmark.
fn tagline(palette: &Palette, width: usize, depth: Depth) -> String {
    const TAGLINE: &str = "The harness that learns. The agent that decides.";
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    let Some(gap) = width
        .checked_sub(TAGLINE.width() + version.width())
        .filter(|g| *g > 0)
    else {
        return render(&[(keep_start(&version, width), palette.dim)], depth);
    };
    render(
        &[
            (TAGLINE.to_string(), palette.dim),
            (" ".repeat(gap), palette.dim),
            (version, palette.accent),
        ],
        depth,
    )
}

// ── Layout ──────────────────────────────────────────────────────────────────

/// A laid-out splash. The caller draws the prompt under it at `prompt_left`.
pub struct Splash {
    pub lines: Vec<String>,
    pub prompt_left: usize,
    pub prompt: String,
}

/// Rows kept free under the art: a blank one, the prompt, a blank one, and
/// two for MCP status.
pub const ROWS_BELOW: usize = 5;

const SHIELD_COLS: usize = 24;
const SHIELD_ROWS: usize = 14;
const GAP: usize = 4;

pub fn splash(design: Design, cols: usize, rows: usize, info: &SplashInfo, depth: Depth) -> Splash {
    let palette = design.palette();
    let room = rows.saturating_sub(ROWS_BELOW);
    let blank = String::new;

    let text = |width: usize| {
        let mut text = info_rows(info, &palette, width, depth);
        text.push(blank());
        text.extend(hint_rows(&palette, width, depth));
        text
    };
    let headed = || {
        let mut block = wordmark(design, depth);
        block.extend([blank(), tagline(&palette, WORDMARK_COLS, depth), blank()]);
        block.extend(text(WORDMARK_COLS));
        block
    };

    let fits = |block: &[String], width: usize| block.len() <= room && width + 2 <= cols;
    let prompt = render(
        &[
            ("❯ ".to_string(), palette.accent),
            ("▌".to_string(), palette.accent),
            ("  start typing, or /help".to_string(), palette.dim),
        ],
        depth,
    );
    let place = |block: Vec<String>, width: usize, text_at: usize| {
        let left = cols.saturating_sub(width) / 2;
        Splash {
            lines: block
                .into_iter()
                .map(|line| format!("{}{line}", " ".repeat(left)))
                .collect(),
            prompt_left: left + text_at,
            prompt: prompt.clone(),
        }
    };

    if design == Design::Sunset {
        let indent = |line: String, by: usize| format!("{}{line}", " ".repeat(by));
        let (sun, height) = (30, 16);
        let mut block: Vec<String> = shield(design, sun, height, depth)
            .into_iter()
            .map(|line| indent(line, (WORDMARK_COLS - sun) / 2))
            .collect();
        block.push(blank());
        block.extend(wordmark(design, depth));
        block.push(horizon(WORDMARK_COLS, depth));
        block.extend([tagline(&palette, WORDMARK_COLS, depth), blank()]);
        block.extend(text(WORDMARK_COLS));
        if fits(&block, WORDMARK_COLS) {
            return place(block, WORDMARK_COLS, 0);
        }
    } else {
        let width = SHIELD_COLS + GAP + WORDMARK_COLS;
        let right = headed();
        let height = right.len().max(SHIELD_ROWS);
        let art = shield(design, SHIELD_COLS, SHIELD_ROWS, depth);
        let block: Vec<String> = (0..height)
            .map(|i| {
                let left = art
                    .get(i)
                    .cloned()
                    .unwrap_or_else(|| " ".repeat(SHIELD_COLS));
                let right = right.get(i).map_or("", String::as_str);
                format!("{left}{}{right}", " ".repeat(GAP))
            })
            .collect();
        if fits(&block, width) {
            return place(block, width, SHIELD_COLS + GAP);
        }
    }

    let block = headed();
    if fits(&block, WORDMARK_COLS) {
        return place(block, WORDMARK_COLS, 0);
    }

    // Small window: the name in plain letters, then what still fits.
    let width = cols.saturating_sub(2).min(WORDMARK_COLS);
    let name = WORD.chars().map(|c| format!("{c} ")).collect::<String>();
    let name = keep_start(name.trim_end(), width);
    let last = name.chars().count().max(2) - 1;
    let mut block = vec![
        name.chars()
            .enumerate()
            .map(|(i, c)| {
                let color = design.wordmark_color(i as f32 / last as f32, 0.6);
                render(&[(c.to_string(), color)], depth)
            })
            .collect(),
        blank(),
    ];
    block.extend(text(width));
    block.truncate(room.max(1));
    place(block, width, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::components::splash::visible_width;

    const NEW: [Design; 3] = [Design::Neon, Design::Steel, Design::Sunset];

    fn info() -> SplashInfo {
        SplashInfo {
            model: "k3.1-pro".into(),
            provider: "kimi".into(),
            permissions: "coding".into(),
            branch: "feature/a-rather-long-branch-name-that-goes-on".into(),
            directory: "/srv/projects/with/a/very/long/path/to/some/deeply/nested/folder".into(),
            session: "6135fb12-ea94-4f8d-9f10-4c1e353bdf36".into(),
            show_shield: true,
        }
    }

    #[test]
    fn never_wider_or_taller_than_the_window() {
        for design in NEW {
            for cols in [1, 8, 20, 40, 62, 63, 80, 90, 91, 100, 200] {
                for rows in [1, 6, 10, 16, 24, 30, 40, 60] {
                    let splash = splash(design, cols, rows, &info(), Depth::True);
                    let widest = splash.lines.iter().map(|l| visible_width(l)).max();
                    assert!(
                        widest.unwrap_or(0) <= cols,
                        "{design:?} is {widest:?} wide in {cols}x{rows}"
                    );
                    assert!(
                        splash.lines.len() <= rows.saturating_sub(ROWS_BELOW).max(1),
                        "{design:?} is {} high in {cols}x{rows}",
                        splash.lines.len()
                    );
                }
            }
        }
    }

    #[test]
    fn info_survives_every_size_that_has_room() {
        for design in NEW {
            for (cols, rows) in [(40, 16), (80, 24), (100, 30), (160, 50)] {
                let text = splash(design, cols, rows, &info(), Depth::Mono)
                    .lines
                    .join("\n");
                for part in ["k3.1-pro", "folder", "coding", "/help"] {
                    assert!(text.contains(part), "{design:?} {cols}x{rows} lacks {part}");
                }
            }
        }
    }

    #[test]
    fn mono_has_no_escapes_and_256_no_truecolor() {
        for design in NEW {
            let mono = splash(design, 120, 50, &info(), Depth::Mono);
            assert!(!mono.lines.concat().contains('\x1b') && !mono.prompt.contains('\x1b'));
            let indexed = splash(design, 120, 50, &info(), Depth::Ansi256)
                .lines
                .concat();
            assert!(indexed.contains("[38;5;") && !indexed.contains("8;2;"));
        }
    }

    #[test]
    fn color_support_is_detected() {
        assert_eq!(
            Depth::detect("1", "truecolor", "xterm-ghostty"),
            Depth::Mono
        );
        assert_eq!(Depth::detect("", "truecolor", "tmux-256color"), Depth::True);
        assert_eq!(Depth::detect("", "", "xterm-ghostty"), Depth::True);
        assert_eq!(Depth::detect("", "", "xterm-256color"), Depth::Ansi256);
    }

    #[test]
    fn wordmark_fills_its_width() {
        let width: usize = WORD.chars().map(|c| glyph_width(c) + 2).sum::<usize>() - 2;
        assert_eq!(width.div_ceil(2), WORDMARK_COLS);
    }

    #[test]
    fn paths_keep_their_end_and_control_characters_go() {
        assert_eq!(keep_end("/a/b/project", 8), "…project");
        assert_eq!(short_directory("/home/x/work", "/home/x"), "~/work");
        assert_eq!(short_directory("/home/xy", "/home/x"), "/home/xy");
        assert_eq!(clean("a\x1b[2Jb\n"), "a[2Jb");
    }

    #[test]
    fn designs_are_found_by_name() {
        assert_eq!(Design::by_name(" Sunset "), Some(Design::Sunset));
        assert_eq!(Design::by_name("nope"), None);
    }
}
