//! Vim Mode Input — Vim keybindings for the TUI input area.
//!
//! Supports Normal, Insert, and Visual modes.
//! Normal mode: h/j/k/l navigation, w/b word movement, x delete, dd delete line,
//!             yy yank, D/Y to the end, p/P paste, i/I/a/A/o/O enter insert,
//!             v/V visual, gg/G/0/$ first and last character, : command line
//! Insert mode: standard typing, Esc to normal
//! Visual mode: h/j/k/l selection, y yank, d delete, x delete, Esc cancel

#![allow(dead_code)]

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

fn prev_char_boundary(s: &str, pos: usize) -> usize {
    s.floor_char_boundary(pos.saturating_sub(1))
}

fn next_char_boundary(s: &str, pos: usize) -> usize {
    s.ceil_char_boundary(pos + 1)
}

/// Where the last character starts.
fn last_char(s: &str) -> usize {
    prev_char_boundary(s, s.len())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VimMode {
    #[default]
    Insert,
    Normal,
    Visual,
    Command,
}

#[derive(Debug, Clone, Default)]
pub struct VimState {
    pub mode: VimMode,
    /// Visual selection start (inclusive).
    pub visual_start: Option<usize>,
    /// Command buffer after `:` in normal mode.
    pub command_buffer: String,
    /// Count prefix for motions (e.g., 3j).
    pub count: Option<usize>,
    /// First key of `dd`, `yy` or `gg`.
    pub pending: Option<char>,
    /// Last operator-pending command (for `.` repeat).
    pub last_command: Option<String>,
    /// Small delete register (for x, dd without yank).
    pub small_register: String,
    /// Yank register.
    pub yank_register: String,
}

impl VimState {
    pub fn new() -> Self {
        Self {
            mode: VimMode::Insert, // Start in insert for approachability; Ctrl+[ or Esc to normal
            visual_start: None,
            command_buffer: String::new(),
            count: None,
            pending: None,
            last_command: None,
            small_register: String::new(),
            yank_register: String::new(),
        }
    }

    pub fn is_normal(&self) -> bool {
        self.mode == VimMode::Normal
    }

    pub fn is_insert(&self) -> bool {
        self.mode == VimMode::Insert
    }

    pub fn is_visual(&self) -> bool {
        self.mode == VimMode::Visual
    }

    pub fn mode_indicator(&self) -> &'static str {
        match self.mode {
            VimMode::Normal => "NORMAL",
            VimMode::Insert => "INSERT",
            VimMode::Visual => "VISUAL",
            VimMode::Command => "COMMAND",
        }
    }

    pub fn mode_color(&self) -> crossterm::style::Color {
        match self.mode {
            VimMode::Normal => crossterm::style::Color::Green,
            VimMode::Insert => crossterm::style::Color::Blue,
            VimMode::Visual => crossterm::style::Color::Yellow,
            VimMode::Command => crossterm::style::Color::Magenta,
        }
    }
}

/// Process a key event in vim mode.
/// Returns (handled, should_submit) where should_submit is true on Enter in
/// insert and normal mode. A key that is not handled is for the program.
pub fn handle_vim_key(
    key: KeyEvent,
    vim: &mut VimState,
    input: &mut String,
    cursor: &mut usize,
) -> (bool, bool) {
    // The text may have been sent, recalled or pasted over since the last key.
    *cursor = input.floor_char_boundary(*cursor);
    let chord = |m| key.modifiers.contains(m);
    let key = if key.code == KeyCode::Char('[') && chord(KeyModifiers::CONTROL) {
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
    } else if chord(KeyModifiers::CONTROL) != chord(KeyModifiers::ALT) {
        // Ctrl+C, Ctrl+P and so on. Both together is AltGr, which types.
        return (false, false);
    } else {
        key
    };
    match vim.mode {
        VimMode::Normal => handle_normal_mode(key, vim, input, cursor),
        VimMode::Insert => handle_insert_mode(key, vim, input, cursor),
        VimMode::Visual => handle_visual_mode(key, vim, input, cursor),
        VimMode::Command => handle_command_mode(key, vim, input, cursor),
    }
}

fn handle_insert_mode(
    key: KeyEvent,
    vim: &mut VimState,
    input: &mut String,
    cursor: &mut usize,
) -> (bool, bool) {
    match key.code {
        KeyCode::Esc => {
            vim.mode = VimMode::Normal;
            // Clamp cursor to valid position
            if *cursor > input.len() {
                *cursor = input.len();
            }
            if !input.is_empty() && *cursor > 0 {
                *cursor = prev_char_boundary(input, *cursor);
            }
            (true, false)
        }
        // A line break, which the program types.
        KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => (false, false),
        KeyCode::Enter => {
            // Submit the input
            (true, true)
        }
        KeyCode::Char(c) => {
            if *cursor <= input.len() {
                let char_len = c.len_utf8();
                input.insert(*cursor, c);
                *cursor += char_len;
            }
            (true, false)
        }
        KeyCode::Backspace => {
            if *cursor > 0 {
                let prev = prev_char_boundary(input, *cursor);
                input.remove(prev);
                *cursor = prev;
            }
            (true, false)
        }
        KeyCode::Delete => {
            if *cursor < input.len() {
                input.remove(*cursor);
            }
            (true, false)
        }
        KeyCode::Left => {
            if *cursor > 0 {
                *cursor = prev_char_boundary(input, *cursor);
            }
            (true, false)
        }
        KeyCode::Right => {
            if *cursor < input.len() {
                *cursor = next_char_boundary(input, *cursor);
            }
            (true, false)
        }
        KeyCode::Home => {
            *cursor = 0;
            (true, false)
        }
        KeyCode::End => {
            *cursor = input.len();
            (true, false)
        }
        _ => (false, false),
    }
}

fn handle_normal_mode(
    key: KeyEvent,
    vim: &mut VimState,
    input: &mut String,
    cursor: &mut usize,
) -> (bool, bool) {
    // Number keys build count prefix
    if let KeyCode::Char(c) = key.code
        && let Some(digit) = c.to_digit(10)
        && (digit > 0 || vim.count.is_some())
    {
        vim.count = Some((vim.count.unwrap_or(0) * 10 + digit as usize).min(999));
        return (true, false);
    }

    if let Some(first) = vim.pending.take() {
        match (first, key.code) {
            ('d', KeyCode::Char('d')) => delete_line(input, cursor, &mut vim.yank_register),
            ('y', KeyCode::Char('y')) => yank_line(input, cursor, &mut vim.yank_register),
            ('g', KeyCode::Char('g')) => *cursor = 0,
            _ => {}
        }
        vim.count = None;
        return (true, false);
    }

    let count = vim.count.take().unwrap_or(1);

    match key.code {
        KeyCode::Char('i') => {
            vim.mode = VimMode::Insert;
            (true, false)
        }
        KeyCode::Char('I') => {
            *cursor = 0;
            vim.mode = VimMode::Insert;
            (true, false)
        }
        KeyCode::Char('a') => {
            if *cursor < input.len() {
                *cursor = next_char_boundary(input, *cursor);
            }
            vim.mode = VimMode::Insert;
            (true, false)
        }
        KeyCode::Char('A') => {
            *cursor = input.len();
            vim.mode = VimMode::Insert;
            (true, false)
        }
        KeyCode::Char('o') => {
            input.insert(*cursor, '\n');
            *cursor += 1;
            vim.mode = VimMode::Insert;
            (true, false)
        }
        KeyCode::Char('O') => {
            // Insert newline before current position
            let pos = *cursor;
            let line_start = input[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
            input.insert(line_start, '\n');
            *cursor = line_start;
            vim.mode = VimMode::Insert;
            (true, false)
        }
        KeyCode::Char('h') | KeyCode::Left | KeyCode::Backspace => {
            for _ in 0..count {
                if *cursor > 0 {
                    *cursor = prev_char_boundary(input, *cursor);
                }
            }
            (true, false)
        }
        KeyCode::Char('j') => {
            // Move to start of next line
            if let Some(next_nl) = input[*cursor..].find('\n') {
                *cursor += next_nl + 1;
            }
            (true, false)
        }
        KeyCode::Char('k') => {
            // Move to start of previous line
            let line_start = input[..*cursor].rfind('\n').map_or(0, |i| i + 1);
            *cursor = input[..line_start.saturating_sub(1)]
                .rfind('\n')
                .map_or(0, |i| i + 1);
            (true, false)
        }
        KeyCode::Char('l') | KeyCode::Right => {
            for _ in 0..count {
                *cursor = next_char_boundary(input, *cursor).min(last_char(input));
            }
            (true, false)
        }
        KeyCode::Char('w') => {
            // Move forward by word
            for _ in 0..count {
                skip_word_forward(input, cursor);
            }
            (true, false)
        }
        KeyCode::Char('b') => {
            // Move backward by word
            for _ in 0..count {
                skip_word_backward(input, cursor);
            }
            (true, false)
        }
        KeyCode::Char('0') => {
            *cursor = 0;
            (true, false)
        }
        KeyCode::Char('$') => {
            *cursor = last_char(input);
            (true, false)
        }
        KeyCode::Char('x') => {
            // Delete char under cursor
            let end = (0..count).fold(*cursor, |at, _| next_char_boundary(input, at));
            if *cursor < end {
                vim.yank_register = input.drain(*cursor..end).collect();
                *cursor = (*cursor).min(last_char(input));
            }
            (true, false)
        }
        KeyCode::Char(c @ ('d' | 'y' | 'g')) => {
            vim.pending = Some(c);
            (true, false)
        }
        KeyCode::Char('D') => {
            delete_to_end(input, cursor, &mut vim.yank_register);
            (true, false)
        }
        KeyCode::Char('Y') => {
            yank_to_end(input, cursor, &mut vim.yank_register);
            (true, false)
        }
        KeyCode::Char('p') => {
            // Paste after cursor
            let text = vim.yank_register.repeat(count);
            if !text.is_empty() {
                let at = next_char_boundary(input, *cursor);
                input.insert_str(at, &text);
                *cursor = prev_char_boundary(input, at + text.len());
            }
            (true, false)
        }
        KeyCode::Char('P') => {
            // Paste before cursor
            input.insert_str(*cursor, &vim.yank_register.repeat(count));
            (true, false)
        }
        KeyCode::Char('v') => {
            vim.mode = VimMode::Visual;
            vim.visual_start = Some(*cursor);
            (true, false)
        }
        KeyCode::Char('V') => {
            vim.mode = VimMode::Visual;
            // Line-wise visual: select current line
            let line_start = input[..*cursor].rfind('\n').map(|i| i + 1).unwrap_or(0);
            vim.visual_start = Some(line_start);
            // Move to end of line
            if let Some(next_nl) = input[*cursor..].find('\n') {
                *cursor += next_nl;
            } else {
                *cursor = last_char(input);
            }
            (true, false)
        }
        KeyCode::Char(':') => {
            vim.mode = VimMode::Command;
            vim.command_buffer.clear();
            (true, false)
        }
        KeyCode::Char('G') => {
            // G — go to end
            *cursor = last_char(input);
            (true, false)
        }
        KeyCode::Enter => {
            // In normal mode, Enter submits
            (true, true)
        }
        // A letter without a meaning must not be typed, nor Esc quit.
        KeyCode::Char(_) | KeyCode::Esc => (true, false),
        _ => (false, false),
    }
}

fn handle_visual_mode(
    key: KeyEvent,
    vim: &mut VimState,
    input: &mut String,
    cursor: &mut usize,
) -> (bool, bool) {
    match key.code {
        KeyCode::Esc => {
            vim.mode = VimMode::Normal;
            vim.visual_start = None;
            (true, false)
        }
        KeyCode::Char('h') | KeyCode::Left => {
            if *cursor > 0 {
                *cursor = prev_char_boundary(input, *cursor);
            }
            (true, false)
        }
        KeyCode::Char('l') | KeyCode::Right => {
            *cursor = next_char_boundary(input, *cursor).min(last_char(input));
            (true, false)
        }
        KeyCode::Char('w') => {
            skip_word_forward(input, cursor);
            *cursor = (*cursor).min(last_char(input));
            (true, false)
        }
        KeyCode::Char('b') => {
            skip_word_backward(input, cursor);
            (true, false)
        }
        KeyCode::Char('0') => {
            *cursor = 0;
            (true, false)
        }
        KeyCode::Char('$' | 'G') => {
            *cursor = last_char(input);
            (true, false)
        }
        KeyCode::Char('d') | KeyCode::Char('x') => {
            if let Some(start) = vim.visual_start {
                // The selection includes the character under its far end,
                // which may be several bytes long.
                let (lo, hi) = if start <= *cursor {
                    (start, next_char_boundary(input, *cursor))
                } else {
                    (*cursor, next_char_boundary(input, start))
                };
                let lo = input.floor_char_boundary(lo.min(input.len()));
                let hi = hi.min(input.len());
                if lo < hi {
                    vim.yank_register = input[lo..hi].to_string();
                    input.replace_range(lo..hi, "");
                    *cursor = lo;
                }
            }
            vim.mode = VimMode::Normal;
            vim.visual_start = None;
            (true, false)
        }
        KeyCode::Char('y') => {
            if let Some(start) = vim.visual_start {
                // The selection includes the character under its far end,
                // which may be several bytes long.
                let (lo, hi) = if start <= *cursor {
                    (start, next_char_boundary(input, *cursor))
                } else {
                    (*cursor, next_char_boundary(input, start))
                };
                let lo = input.floor_char_boundary(lo.min(input.len()));
                let hi = hi.min(input.len());
                if lo < hi {
                    vim.yank_register = input[lo..hi].to_string();
                }
            }
            vim.mode = VimMode::Normal;
            vim.visual_start = None;
            (true, false)
        }
        KeyCode::Char(_) | KeyCode::Enter | KeyCode::Backspace | KeyCode::Delete => (true, false),
        _ => (false, false),
    }
}

fn handle_command_mode(
    key: KeyEvent,
    vim: &mut VimState,
    input: &mut String,
    cursor: &mut usize,
) -> (bool, bool) {
    match key.code {
        KeyCode::Esc => {
            vim.mode = VimMode::Normal;
            vim.command_buffer.clear();
            (true, false)
        }
        KeyCode::Enter => {
            let cmd = vim.command_buffer.clone();
            vim.command_buffer.clear();
            vim.mode = VimMode::Normal;
            execute_vim_command(&cmd, input, cursor)
        }
        KeyCode::Char(c) => {
            vim.command_buffer.push(c);
            (true, false)
        }
        KeyCode::Backspace => {
            vim.command_buffer.pop();
            (true, false)
        }
        _ => (false, false),
    }
}

fn execute_vim_command(cmd: &str, input: &mut String, cursor: &mut usize) -> (bool, bool) {
    match cmd {
        "q" | "quit" => {
            // Signal quit — handled at App level
            (true, false)
        }
        "w" | "write" => {
            // No-op in this context (no file to write)
            (true, false)
        }
        "wq" => {
            // Write and quit
            (true, false)
        }
        "x" | "xit" => {
            // Same as wq
            (true, false)
        }
        "clear" | "%d" => {
            input.clear();
            *cursor = 0;
            (true, false)
        }
        s if s.starts_with("s/") => {
            // Simple substitute: s/old/new/
            let parts: Vec<&str> = s[2..].split('/').collect();
            if parts.len() >= 2 {
                let old = parts[0];
                let new = parts[1];
                if !old.is_empty() {
                    *input = input.replace(old, new);
                }
                *cursor = input.floor_char_boundary(*cursor);
            }
            (true, false)
        }
        n if n.parse::<usize>().is_ok() => {
            // :<number> — go to line
            let line = n.parse::<usize>().unwrap_or(1).saturating_sub(1);
            *cursor = input.split_inclusive('\n').take(line).map(str::len).sum();
            (true, false)
        }
        _ => (true, false),
    }
}

fn skip_word_forward(input: &str, cursor: &mut usize) {
    let rest = &input[*cursor..];
    let word = rest
        .find(|c: char| !c.is_alphanumeric())
        .unwrap_or(rest.len());
    let gap = rest[word..]
        .find(char::is_alphanumeric)
        .unwrap_or(rest.len() - word);
    *cursor += word + gap;
}

fn skip_word_backward(input: &str, cursor: &mut usize) {
    let before = input[..*cursor].trim_end_matches(|c: char| !c.is_alphanumeric());
    *cursor = before
        .char_indices()
        .rev()
        .find(|(_, c)| !c.is_alphanumeric())
        .map_or(0, |(at, c)| at + c.len_utf8());
}

fn delete_line(input: &mut String, cursor: &mut usize, register: &mut String) {
    let line_start = input[..*cursor].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_end = input[*cursor..]
        .find('\n')
        .map(|i| *cursor + i + 1)
        .unwrap_or(input.len());
    *register = input[line_start..line_end].to_string();
    input.replace_range(line_start..line_end, "");
    *cursor = line_start.min(input.len());
}

fn delete_to_end(input: &mut String, cursor: &mut usize, register: &mut String) {
    if *cursor < input.len() {
        *register = input[*cursor..].to_string();
        input.truncate(*cursor);
    }
}

fn yank_line(input: &mut str, cursor: &mut usize, register: &mut String) {
    let line_start = input[..*cursor].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_end = input[*cursor..]
        .find('\n')
        .map(|i| *cursor + i)
        .unwrap_or(input.len());
    *register = input[line_start..line_end].to_string();
}

fn yank_to_end(input: &mut str, cursor: &mut usize, register: &mut String) {
    if *cursor < input.len() {
        *register = input[*cursor..].to_string();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(vim: &mut VimState, input: &mut String, cursor: &mut usize, code: KeyCode) -> bool {
        let key = KeyEvent::new(code, KeyModifiers::NONE);
        let (handled, submit) = handle_vim_key(key, vim, input, cursor);
        assert!(input.is_char_boundary(*cursor), "{input:?} at {cursor}");
        assert!(!submit || handled);
        handled
    }

    /// Type `keys`, with `⎋` for Esc and `⏎` for Enter.
    fn run(start: &str, keys: &str) -> (String, usize) {
        let (mut vim, mut input, mut cursor) = (VimState::new(), start.to_string(), start.len());
        for c in keys.chars() {
            let code = match c {
                '⎋' => KeyCode::Esc,
                '⏎' => KeyCode::Enter,
                c => KeyCode::Char(c),
            };
            assert!(press(&mut vim, &mut input, &mut cursor, code), "{c}");
        }
        (input, cursor)
    }

    #[test]
    fn keys_do_what_vim_does() {
        for (start, keys, text) in [
            ("", "abc", "abc"),
            ("one two", "⎋0x", "ne two"),
            ("one two", "⎋0wiX", "one Xtwo"),
            ("one two", "⎋biX", "one Xtwo"),
            ("one two", "⎋0wD", "one "),
            ("one\ntwo\nthree", "⎋kdd", "one\nthree"),
            ("one\ntwo", "⎋0yyP", "oneone\ntwo"),
            ("ab", "⎋0xp", "ba"),
            ("ab", "⎋0x3p", "baaa"),
            ("one two", "⎋0vwd", "wo"),
            ("one\ntwo", "⎋:2⏎iX", "one\nXtwo"),
            ("a.b.", "⎋:s/./, /⏎", "a, b, "),
            ("one", "⎋ggiX", "Xone"),
            // Letters without a meaning, and a broken-off pair, do nothing.
            ("one", "⎋qzQ⎋⎋dw", "one"),
            // Characters of several bytes.
            ("é日本", "⎋$x", "é日"),
            ("é日本", "⎋0GaX", "é日本X"),
            ("é日本", "⎋0lx", "é本"),
            ("é日本", "⎋Vd", ""),
            ("日\né", "⎋kx", "\né"),
        ] {
            assert_eq!(run(start, keys).0, text, "{start:?} {keys}");
        }
    }

    #[test]
    fn chords_and_navigation_are_left_to_the_program() {
        for mode in [VimMode::Insert, VimMode::Normal, VimMode::Visual] {
            let mut vim = VimState::new();
            vim.mode = mode;
            let (mut input, mut cursor) = ("text".to_string(), 2);
            for code in ['c', 'd', 'p', 'y'] {
                let key = KeyEvent::new(KeyCode::Char(code), KeyModifiers::CONTROL);
                let result = handle_vim_key(key, &mut vim, &mut input, &mut cursor);
                assert_eq!(result, (false, false), "Ctrl+{code}");
            }
            assert!(!press(&mut vim, &mut input, &mut cursor, KeyCode::PageUp));
            assert_eq!((input.as_str(), cursor), ("text", 2));
        }
    }

    #[test]
    fn no_sequence_of_keys_splits_a_character() {
        let keys: Vec<char> = "⎋⎋⎋iIaAoOhjklwb0$xdDyYpPvVG:gs/12⏎é日🦞\n"
            .chars()
            .collect();
        let mut seed = 7u64;
        for _ in 0..300 {
            let (mut vim, mut input, mut cursor) =
                (VimState::new(), "é日本 🦞\nab c\n".to_string(), 3);
            for _ in 0..200 {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let code = match keys[(seed >> 33) as usize % keys.len()] {
                    '⎋' => KeyCode::Esc,
                    '⏎' => KeyCode::Enter,
                    c => KeyCode::Char(c),
                };
                press(&mut vim, &mut input, &mut cursor, code);
                if input.len() > 2000 {
                    input.clear();
                }
            }
        }
    }
}
