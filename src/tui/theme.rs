#![allow(dead_code)]

/// Blackshield theme system for OpenShield.
///
/// Blood, steel, bone, and void — the same palette as the Blackshield
/// Mercenary desktop theme. This module uses raw ANSI color codes (via
/// crossterm) instead of ratatui's Style system.
pub use crossterm::style::Color;

#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub name: &'static str,
    pub bg: Color,
    pub fg: Color,
    pub accent: Color,
    pub accent_secondary: Color,
    pub accent_tertiary: Color,
    pub muted: Color,
    pub border: Color,
    pub border_focused: Color,
    pub error: Color,
    pub success: Color,
    pub warning: Color,
    pub selection: Color,
    pub highlight: Color,
    pub shield: Color,
}

impl Default for Theme {
    fn default() -> Self {
        Self::neon()
    }
}

impl Theme {
    pub fn by_name(name: &str) -> Option<Self> {
        match name {
            "neon" => Some(Self::neon()),
            "blackshield" | "default" => Some(Self::blackshield()),
            "steel_blue" => Some(Self::steel_blue()),
            "high_contrast" => Some(Self::high_contrast()),
            _ => None,
        }
    }

    pub fn names() -> Vec<&'static str> {
        vec!["neon", "blackshield", "steel_blue", "high_contrast"]
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn border_unfocused(&self) -> Color {
        self.border
    }

    /// True for the neon theme that matches the splash.
    pub fn is_neon(&self) -> bool {
        self.name == "neon"
    }

    /// Neon palette, taken from the splash (`splash_art`).
    pub const fn neon() -> Self {
        Self {
            name: "neon",
            bg: rgb(neon::NIGHT),
            fg: rgb(neon::LAVENDER),
            accent: rgb(neon::CYAN),
            accent_secondary: rgb(neon::PINK),
            accent_tertiary: rgb(neon::ICE),
            muted: rgb(neon::DUSK),
            border: Color::Rgb {
                r: 74,
                g: 48,
                b: 120,
            }, // dim violet rule
            border_focused: rgb(neon::VIOLET),
            error: Color::Rgb {
                r: 255,
                g: 92,
                b: 122,
            }, // hot red, kept for errors and danger only
            success: Color::Rgb {
                r: 124,
                g: 242,
                b: 154,
            }, // mint, for added diff lines
            warning: rgb(neon::SUN),
            selection: Color::Rgb {
                r: 59,
                g: 27,
                b: 105,
            }, // deep violet
            highlight: rgb(neon::PINK),
            shield: rgb(neon::CYAN),
        }
    }

    /// Black Steel palette (docs/brand/tokens.css).
    pub const fn blackshield() -> Self {
        Self {
            name: "blackshield",
            bg: Color::Rgb {
                r: 14,
                g: 14,
                b: 18,
            }, // void #0E0E12
            fg: Color::Rgb {
                r: 228,
                g: 222,
                b: 210,
            }, // bone #E4DED2
            accent: Color::Rgb {
                r: 193,
                g: 18,
                b: 31,
            }, // blood #C1121F
            accent_secondary: Color::Rgb {
                r: 212,
                g: 167,
                b: 44,
            }, // ember #D4A72C
            accent_tertiary: Color::Rgb {
                r: 154,
                g: 160,
                b: 168,
            }, // steel #9AA0A8
            muted: Color::Rgb {
                r: 154,
                g: 160,
                b: 168,
            }, // steel #9AA0A8
            border: Color::Rgb {
                r: 52,
                g: 52,
                b: 63,
            }, // edge #34343F
            border_focused: Color::Rgb {
                r: 193,
                g: 18,
                b: 31,
            }, // blood
            error: Color::Rgb {
                r: 224,
                g: 48,
                b: 60,
            }, // blood-hi #E0303C
            success: Color::Rgb {
                r: 94,
                g: 158,
                b: 90,
            }, // moss #5E9E5A
            warning: Color::Rgb {
                r: 212,
                g: 167,
                b: 44,
            }, // ember
            selection: Color::Rgb {
                r: 193,
                g: 18,
                b: 31,
            }, // blood
            highlight: Color::Rgb {
                r: 224,
                g: 48,
                b: 60,
            }, // blood-hi #E0303C
            shield: Color::Rgb {
                r: 193,
                g: 18,
                b: 31,
            }, // blood shield
        }
    }

    pub const fn steel_blue() -> Self {
        Self {
            name: "steel_blue",
            bg: Color::Rgb {
                r: 13,
                g: 13,
                b: 17,
            },
            fg: Color::Rgb {
                r: 216,
                g: 211,
                b: 200,
            },
            accent: Color::Rgb {
                r: 123,
                g: 157,
                b: 196,
            }, // steel-blue-bright #7B9DC4
            accent_secondary: Color::Rgb {
                r: 201,
                g: 162,
                b: 39,
            },
            accent_tertiary: Color::Rgb {
                r: 164,
                g: 80,
                b: 139,
            }, // royal-purple #A4508B
            muted: Color::Rgb {
                r: 138,
                g: 143,
                b: 152,
            },
            border: Color::Rgb {
                r: 26,
                g: 26,
                b: 32,
            },
            border_focused: Color::Rgb {
                r: 123,
                g: 157,
                b: 196,
            },
            error: Color::Rgb {
                r: 193,
                g: 18,
                b: 31,
            },
            success: Color::Rgb {
                r: 106,
                g: 153,
                b: 78,
            },
            warning: Color::Rgb {
                r: 201,
                g: 162,
                b: 39,
            },
            selection: Color::Rgb {
                r: 22,
                g: 22,
                b: 28,
            }, // steel #16161C
            highlight: Color::Rgb {
                r: 123,
                g: 157,
                b: 196,
            },
            shield: Color::Rgb {
                r: 193,
                g: 18,
                b: 31,
            },
        }
    }

    pub const fn high_contrast() -> Self {
        Self {
            name: "high_contrast",
            bg: Color::Black,
            fg: Color::White,
            accent: Color::Red,
            accent_secondary: Color::Yellow,
            accent_tertiary: Color::Cyan,
            muted: Color::Grey,
            border: Color::White,
            border_focused: Color::Red,
            error: Color::Red,
            success: Color::Green,
            warning: Color::Yellow,
            selection: Color::DarkGrey,
            highlight: Color::White,
            shield: Color::Red,
        }
    }
}

/// The splash's neon palette, shared so the chat screen and the splash
/// always use the same colors.
pub mod neon {
    pub type Rgb = (u8, u8, u8);
    pub const NIGHT: Rgb = (0x1A, 0x0B, 0x2E);
    pub const PINK: Rgb = (255, 43, 214);
    pub const ROSE: Rgb = (255, 126, 219);
    pub const VIOLET: Rgb = (168, 85, 247);
    pub const CYAN: Rgb = (0, 240, 255);
    pub const ICE: Rgb = (190, 250, 255);
    pub const LAVENDER: Rgb = (233, 221, 255);
    pub const DUSK: Rgb = (150, 122, 200);
    pub const SUN: Rgb = (255, 225, 77);
}

const fn rgb(c: (u8, u8, u8)) -> Color {
    Color::Rgb {
        r: c.0,
        g: c.1,
        b: c.2,
    }
}

fn mix(a: (u8, u8, u8), b: (u8, u8, u8), t: f32) -> (u8, u8, u8) {
    let t = t.clamp(0.0, 1.0);
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    (m(a.0, b.0), m(a.1, b.1), m(a.2, b.2))
}

/// Color at `t` (0 to 1) along the cyan, violet, pink neon gradient.
pub fn neon_gradient(t: f32) -> Color {
    let stops = [neon::CYAN, neon::VIOLET, neon::PINK];
    let at = t.clamp(0.0, 1.0) * 2.0;
    let i = (at as usize).min(1);
    rgb(mix(stops[i], stops[i + 1], at - i as f32))
}

/// A horizontal rule `width` cells wide. The neon theme paints it with the
/// cyan, violet, pink gradient; other themes use `plain`.
pub fn rule(width: usize, plain: Color) -> String {
    if !current_theme().is_neon() {
        return format!("{}{}{}", ansi_fg(plain), "─".repeat(width), ansi_reset());
    }
    let mut out = String::new();
    let last = width.saturating_sub(1).max(1) as f32;
    for i in 0..width {
        out.push_str(&ansi_fg(neon_gradient(i as f32 / last)));
        out.push('─');
    }
    out.push_str(ansi_reset());
    out
}

/// Label and value colors of an info row: violet labels and light values in
/// the neon theme, muted labels and body text otherwise.
pub fn info_label_color() -> Color {
    let t = current_theme();
    if t.is_neon() {
        rgb(neon::VIOLET)
    } else {
        t.muted
    }
}

/// Mark and color for a message role.
pub fn role_style(role: &str) -> (&'static str, Color, &'static str) {
    let t = current_theme();
    if t.is_neon() {
        return match role {
            "user" => ("›", rgb(neon::PINK), "You"),
            "assistant" => (">_", rgb(neon::CYAN), "OpenShield"),
            "system" => ("::", rgb(neon::VIOLET), "System"),
            _ => ("??", t.fg, "Unknown"),
        };
    }
    match role {
        "user" => ("👤", t.accent_secondary, "You"),
        "assistant" => ("🛡", t.accent, "OpenShield"),
        "system" => ("📋", t.muted, "System"),
        _ => ("❓", t.fg, "Unknown"),
    }
}

/// Body color for a system message in the neon theme: errors and blocked
/// actions in red, warnings and approval requests in yellow. Returns None
/// to keep the normal body color.
pub fn system_body_color(content: &str) -> Option<Color> {
    let t = current_theme();
    if !t.is_neon() {
        return None;
    }
    let start = content.trim_start();
    if start.contains("Approval required") || start.contains("requires approval") {
        Some(t.warning)
    } else if start.starts_with('❌')
        || start.starts_with('🚫')
        || start.starts_with("Tool execution failed")
        || start.starts_with("Error:")
        || start.starts_with("[API error")
        || start.starts_with("Harness error")
        || start.contains("API error")
    {
        Some(t.error)
    } else if start.starts_with('⚠')
        || start.starts_with("🔒 Tool")
        || start.contains("requires approval")
    {
        Some(t.warning)
    } else {
        None
    }
}

// Global theme instance (set at startup). Neon is the default.
static mut CURRENT_THEME: Theme = Theme::neon();

pub fn set_theme(theme: Theme) {
    unsafe {
        CURRENT_THEME = theme;
    }
}

pub fn current_theme() -> Theme {
    unsafe { CURRENT_THEME }
}

// ── ANSI color helpers ──────────────────────────────────────────────────────

/// Convert a crossterm Color to an ANSI foreground escape sequence.
pub fn ansi_fg(color: Color) -> String {
    match color {
        Color::Rgb { r, g, b } => format!("\x1b[38;2;{r};{g};{b}m"),
        Color::Black => "\x1b[30m".to_string(),
        Color::DarkGrey => "\x1b[90m".to_string(),
        Color::Red => "\x1b[91m".to_string(),
        Color::Green => "\x1b[92m".to_string(),
        Color::Yellow => "\x1b[93m".to_string(),
        Color::Blue => "\x1b[94m".to_string(),
        Color::Magenta => "\x1b[95m".to_string(),
        Color::Cyan => "\x1b[96m".to_string(),
        Color::White => "\x1b[97m".to_string(),
        Color::Grey => "\x1b[37m".to_string(),
        _ => "\x1b[0m".to_string(),
    }
}

/// Convert a crossterm Color to an ANSI background escape sequence.
pub fn ansi_bg(color: Color) -> String {
    match color {
        Color::Rgb { r, g, b } => format!("\x1b[48;2;{r};{g};{b}m"),
        Color::Black => "\x1b[40m".to_string(),
        Color::DarkGrey => "\x1b[100m".to_string(),
        Color::Red => "\x1b[101m".to_string(),
        Color::Green => "\x1b[102m".to_string(),
        Color::Yellow => "\x1b[103m".to_string(),
        Color::Blue => "\x1b[104m".to_string(),
        Color::Magenta => "\x1b[105m".to_string(),
        Color::Cyan => "\x1b[106m".to_string(),
        Color::White => "\x1b[107m".to_string(),
        Color::Grey => "\x1b[47m".to_string(),
        _ => "\x1b[0m".to_string(),
    }
}

pub fn ansi_reset() -> &'static str {
    "\x1b[0m"
}

/// Colorize a string with foreground color.
pub fn colorize(text: &str, color: Color) -> String {
    format!("{}{}{}", ansi_fg(color), text, ansi_reset())
}

/// Colorize with bold.
pub fn bold(text: &str, color: Color) -> String {
    format!("\x1b[1m{}{}{}", ansi_fg(color), text, ansi_reset())
}

/// Colorize with italic.
pub fn italic(text: &str, color: Color) -> String {
    format!("\x1b[3m{}{}{}", ansi_fg(color), text, ansi_reset())
}

/// Colorize with bold + italic.
pub fn bold_italic(text: &str, color: Color) -> String {
    format!("\x1b[1;3m{}{}{}", ansi_fg(color), text, ansi_reset())
}

/// Underlined text with color.
pub fn underlined(text: &str, color: Color) -> String {
    format!("\x1b[4m{}{}{}", ansi_fg(color), text, ansi_reset())
}

// ── Convenience colorizers using current theme ───────────────────────────────

pub fn text_color(text: &str) -> String {
    colorize(text, current_theme().fg)
}

pub fn accent_color(text: &str) -> String {
    colorize(text, current_theme().accent)
}

pub fn accent_secondary_color(text: &str) -> String {
    colorize(text, current_theme().accent_secondary)
}

pub fn accent_tertiary_color(text: &str) -> String {
    colorize(text, current_theme().accent_tertiary)
}

pub fn muted_color(text: &str) -> String {
    colorize(text, current_theme().muted)
}

pub fn border_color(text: &str) -> String {
    colorize(text, current_theme().border)
}

pub fn focused_border_color(text: &str) -> String {
    colorize(text, current_theme().border_focused)
}

pub fn error_color(text: &str) -> String {
    colorize(text, current_theme().error)
}

pub fn success_color(text: &str) -> String {
    colorize(text, current_theme().success)
}

pub fn warning_color(text: &str) -> String {
    colorize(text, current_theme().warning)
}

pub fn selection_color(text: &str) -> String {
    colorize(text, current_theme().selection)
}

pub fn highlight_color(text: &str) -> String {
    bold(text, current_theme().highlight)
}

pub fn shield_color(text: &str) -> String {
    bold(text, current_theme().shield)
}

pub fn title_color(text: &str) -> String {
    bold(text, current_theme().accent_secondary)
}

pub fn tool_color(text: &str) -> String {
    colorize(text, current_theme().accent)
}

pub fn wordmark_color(text: &str) -> String {
    bold(text, current_theme().accent_secondary)
}

pub fn prompt_color(text: &str) -> String {
    italic(text, current_theme().muted)
}

pub fn user_msg_color(text: &str) -> String {
    colorize(text, current_theme().accent_tertiary)
}

pub fn assistant_msg_color(text: &str) -> String {
    colorize(text, current_theme().fg)
}

pub fn system_msg_color(text: &str) -> String {
    colorize(text, current_theme().muted)
}

/// Set background color for a region (using ANSI bg + fg reset after).
pub fn bg_colored(text: &str, bg: Color, fg: Color) -> String {
    format!("{}{}{}{}", ansi_bg(bg), ansi_fg(fg), text, ansi_reset())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The current theme is global, so tests that switch it run one at a time.
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn neon_is_listed_and_selectable() {
        assert_eq!(Theme::names().first(), Some(&"neon"));
        assert!(Theme::by_name("neon").unwrap().is_neon());
        assert!(!Theme::by_name("blackshield").unwrap().is_neon());
        assert!(!Theme::by_name("default").unwrap().is_neon());
        assert!(Theme::default().is_neon());
        for name in Theme::names() {
            assert!(Theme::by_name(name).is_some(), "{name}");
        }
    }

    #[test]
    fn neon_palette_matches_the_splash() {
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t = Theme::neon();
        assert_eq!(t.bg, rgb(neon::NIGHT));
        assert_eq!(t.fg, rgb(neon::LAVENDER));
        assert_eq!(t.accent, rgb(neon::CYAN));
        assert_eq!(info_label_probe(), rgb(neon::VIOLET));
    }

    fn info_label_probe() -> Color {
        info_label_color()
    }

    #[test]
    fn role_marks_differ_by_theme_and_keep_their_width() {
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_theme(Theme::neon());
        let (a, ca, _) = role_style("assistant");
        let (u, cu, _) = role_style("user");
        let (s, cs, _) = role_style("system");
        assert_eq!((a, u, s), (">_", "›", "::"));
        assert!(ca != cu && cu != cs && ca != cs);
        set_theme(Theme::blackshield());
        assert_eq!(role_style("assistant").0, "🛡");
        assert_eq!(role_style("user").0, "👤");
        assert_eq!(role_style("system").0, "📋");
        set_theme(Theme::neon());
    }

    #[test]
    fn gradient_runs_from_cyan_through_violet_to_pink() {
        assert_eq!(neon_gradient(0.0), rgb(neon::CYAN));
        assert_eq!(neon_gradient(0.5), rgb(neon::VIOLET));
        assert_eq!(neon_gradient(1.0), rgb(neon::PINK));
    }

    #[test]
    fn system_colors_only_apply_in_neon() {
        let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_theme(Theme::neon());
        assert_eq!(
            system_body_color("Harness error: API error 500"),
            Some(Theme::neon().error)
        );
        assert_eq!(
            system_body_color("Tool execution failed: Approval required: sudo"),
            Some(Theme::neon().warning)
        );
        assert_eq!(system_body_color("Shields up."), None);
        set_theme(Theme::blackshield());
        assert_eq!(system_body_color("❌ failed"), None);
        set_theme(Theme::neon());
    }
}
