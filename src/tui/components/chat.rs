use std::io::{self, Write};

use crossterm::{
    cursor::MoveTo,
    queue,
    style::{Print, ResetColor, SetForegroundColor},
};

use crate::tui::code_display::render_content_lines;
use crate::tui::theme::*;
use crate::tui::{App, ChatMessage, strip_think_tags, strip_tool_lines};

/// Draw the unified message feed — full width, no borders, everything scrolls.
/// `area` is (x, y, width, height) in terminal coordinates.
///
/// ANTI-FLICKER: no per-line Clear(UntilNewLine), no flush. The caller handles
/// clearing the entire screen once and flushing once at frame end.
pub fn draw_unified_feed(
    out: &mut impl Write,
    app: &mut App,
    area: (u16, u16, u16, u16),
) -> io::Result<()> {
    let (x, y, width, height) = area;

    let inner_width = width.saturating_sub(2); // 1-char padding each side
    let inner_height = height as usize;
    let all_lines = feed_lines(app, inner_width);

    // Store feed geometry so scroll math (scroll_up/down, PgUp/PgDn, wheel)
    // works in real rendered lines, then resolve the effective scroll offset
    // (tail-follow pins to the bottom unless the user scrolled up).
    let total_lines = all_lines.len();
    app.feed_total_lines = total_lines;
    app.feed_viewport = inner_height;
    let scroll = app.effective_scroll();

    // Draw visible lines — NO Clear(UntilNewLine), just Print. The screen was
    // already cleared once by the caller at frame start.
    let mut current_row = 0u16;
    for line in all_lines.iter().skip(scroll).take(inner_height) {
        let draw_x = x + 1; // 1-char left padding
        queue!(
            out,
            MoveTo(draw_x, y + current_row),
            Print(line),
            ResetColor,
        )?;
        current_row += 1;
    }

    // Clear remaining rows — only needed for the bottom of the feed area when
    // there aren't enough lines to fill it. Still no per-line clear needed
    // because the screen was cleared at frame start.
    for row in current_row..height {
        queue!(out, MoveTo(x + 1, y + row), Print(" "), ResetColor,)?;
    }

    Ok(())
}

/// Every line of the feed: system info header, messages, streaming content
/// and reasoning. Mouse selection works on the same lines.
pub(crate) fn feed_lines(app: &App, inner_width: u16) -> Vec<String> {
    let mut all_lines: Vec<String> = Vec::new();

    // ── System info header (scrolls with feed) ───────────────────────────────
    all_lines.push(format_info_line("Model", &app.model, inner_width as usize));
    all_lines.push(format_info_line(
        "Session",
        &app.session_id[..app.session_id.len().min(24)],
        inner_width as usize,
    ));
    all_lines.push(format_info_line(
        "Ctx",
        &format!("{} / {}", app.context_used(), app.model_context_length),
        inner_width as usize,
    ));
    all_lines.push(format_info_line(
        "Tokens",
        &app.tokens_used.to_string(),
        inner_width as usize,
    ));
    all_lines.push(format_info_line(
        "Tools",
        &app.tool_calls_count.to_string(),
        inner_width as usize,
    ));
    all_lines.push(format_info_line(
        "Branch",
        app.branches
            .get(app.active_branch)
            .map_or("main", |b| b.name.as_str()),
        inner_width as usize,
    ));

    // Separator
    if current_theme().is_neon() {
        all_lines.push(crate::tui::theme::rule(
            inner_width as usize,
            current_theme().border,
        ));
    } else {
        all_lines.push(format!(
            "{}─{}",
            ansi_fg(current_theme().border),
            ansi_reset()
        ));
    }

    // ── Messages ────────────────────────────────────────────────────────────
    for (idx, msg) in app.messages.iter().enumerate() {
        let is_selected =
            app.mode == crate::tui::AppMode::CopySelect && app.copy_selected_idx == Some(idx);
        let msg_lines = format_message(msg, inner_width as usize, is_selected);
        all_lines.extend(msg_lines);
        // Thin separator between messages
        all_lines.push(String::new());
    }

    // ── Streaming content (if active) ───────────────────────────────────────
    if app.is_streaming && !app.streaming_content.is_empty() {
        let streaming_lines =
            format_streaming_content(&live_answer(&app.streaming_content), inner_width as usize);
        all_lines.extend(streaming_lines);
    }

    // ── Reasoning content (if active) ───────────────────────────────────────
    if app.is_reasoning && !app.reasoning_content.is_empty() {
        let reasoning_lines = format_reasoning_content(
            &strip_tool_lines(&app.reasoning_content),
            inner_width as usize,
        );
        all_lines.extend(reasoning_lines);
    }

    all_lines
}

/// Format a single chat message into displayable strings with ANSI colors.
/// When `is_selected` is true, the message header is highlighted to indicate
/// it will be copied on Enter.
/// Text from a model, a tool or a file, made safe to print: escape sequences
/// and other control characters in it would otherwise be obeyed by the
/// terminal (move the cursor, recolour or clear the screen, set the title,
/// write the clipboard). Newlines stay, tabs become spaces, the rest is shown
/// as a visible symbol.
pub(crate) fn printable(text: &str) -> std::borrow::Cow<'_, str> {
    let unsafe_char = |c: char| {
        (c.is_control() && c != '\n')
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    if !text.chars().any(unsafe_char) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\t' => out.push_str("    "),
            '\r' if chars.peek() == Some(&'\n') => {}
            '\r' => out.push('\n'),
            '\u{1b}' => out.push('␛'),
            c if unsafe_char(c) => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
    std::borrow::Cow::Owned(out)
}

fn format_message(msg: &ChatMessage, width: usize, is_selected: bool) -> Vec<String> {
    let mut lines = Vec::new();

    let theme = current_theme();
    let (role_icon, role_color, role_name) = crate::tui::theme::role_style(&msg.role);

    // Role header with icon and name
    let header = if is_selected {
        format!(
            "{}▶ {} {} {}{}{}",
            ansi_fg(theme.accent_secondary),
            role_icon,
            role_name,
            ansi_fg(theme.muted),
            " [COPY]",
            ansi_reset()
        )
    } else {
        format!(
            "{}{} {} {}{}",
            ansi_fg(role_color),
            role_icon,
            role_name,
            ansi_fg(theme.muted),
            ansi_reset()
        )
    };
    lines.push(header);

    // Inline diff/preview for code-writing tool calls (edit/write/patch).
    // Body lines are classified by their leading char: '-' removed, '+'
    // added, '·' context, '…' truncation footer. Wrapped before coloring so
    // escape codes never interfere with width math.
    if let Some(ref tr) = msg.tool_render {
        let theme = current_theme();
        let op_label = match tr.op {
            "write" => "write",
            "patch" => "patch",
            _ => "edit",
        };
        lines.push(format!(
            "{}⚒ {} → {}{}",
            ansi_fg(theme.accent_tertiary),
            op_label,
            printable(&tr.path).replace('\n', " "),
            ansi_reset()
        ));
        for body_line in printable(&tr.body).lines() {
            let color = match body_line.chars().next() {
                Some('-') => theme.error,
                Some('+') => theme.success,
                Some('…') => theme.muted,
                _ => theme.muted,
            };
            let wrapped = wrap_line(body_line, width.saturating_sub(4));
            for w in wrapped {
                lines.push(format!("{}  {}{}", ansi_fg(color), w, ansi_reset()));
            }
        }
    }

    // Content lines (word-wrapped). Assistant messages get the visible
    // code-writing display: fenced blocks become bordered, highlighted panels.
    let content = printable(&msg.content);
    if msg.role == "assistant" {
        lines.extend(render_content_lines(
            &content,
            width.saturating_sub(2),
            theme.fg,
        ));
    } else {
        let body = if msg.role == "system" {
            crate::tui::theme::system_body_color(&content).unwrap_or(theme.fg)
        } else {
            theme.fg
        };
        for content_line in content.lines() {
            let wrapped = wrap_line(content_line, width.saturating_sub(2));
            for w in wrapped {
                lines.push(format!("{}{}{}", ansi_fg(body), w, ansi_reset()));
            }
        }
    }

    // Multi-model responses
    for response in &msg.multi_model_responses {
        lines.push(format!(
            "{}  ↳ {} ({}ms, {}tok){}",
            ansi_fg(theme.muted),
            printable(&response.model_name).replace('\n', " "),
            response.latency_ms,
            response.tokens,
            ansi_reset()
        ));
        for line in printable(&response.content).lines() {
            let wrapped = wrap_line(line, width.saturating_sub(6));
            for w in wrapped {
                lines.push(format!("{}    {}{}", ansi_fg(theme.muted), w, ansi_reset()));
            }
        }
    }

    lines
}

/// The answer so far without think blocks and `TOOL:` lines. Works on the
/// whole text: a chunk alone does not show where a line or a block ends, and
/// cleaning each one lost the spaces and line breaks between them.
pub(crate) fn live_answer(text: &str) -> String {
    let mut shown = strip_think_tags(text);
    if let Some(open) = shown.find("<think>") {
        shown.truncate(open);
    }
    strip_tool_lines(&shown)
}

fn format_streaming_content(content: &str, width: usize) -> Vec<String> {
    let content = printable(content);
    let content = content.as_ref();
    let mut lines = Vec::new();
    let theme = current_theme();
    let (mark, mark_color, _) = crate::tui::theme::role_style("assistant");
    let header = if theme.is_neon() {
        format!(
            "{}{} OpenShield {}(streaming…){}",
            ansi_fg(mark_color),
            mark,
            ansi_fg(theme.muted),
            ansi_reset()
        )
    } else {
        format!(
            "{}🛡 Shield {}(streaming…){}",
            ansi_fg(theme.highlight),
            ansi_fg(theme.muted),
            ansi_reset()
        )
    };
    lines.push(header);

    // Live code-writing display for streamed assistant output: re-render the
    // accumulated buffer each frame so open fences show a "writing…" footer.
    lines.extend(render_content_lines(
        content,
        width.saturating_sub(2),
        theme.fg,
    ));
    lines
}

fn format_reasoning_content(content: &str, width: usize) -> Vec<String> {
    let content = printable(content);
    let content = content.as_ref();
    let mut lines = Vec::new();
    let theme = current_theme();
    let header = format!(
        "{}💭 Reasoning {}(thinking…){}",
        ansi_fg(theme.muted),
        ansi_fg(theme.muted),
        ansi_reset()
    );
    lines.push(header);

    for line in content.lines() {
        let wrapped = wrap_line(line, width.saturating_sub(2));
        for w in wrapped {
            lines.push(format!("{}{}{}", ansi_fg(theme.muted), w, ansi_reset()));
        }
    }
    lines
}

fn format_info_line(label: &str, value: &str, width: usize) -> String {
    let theme = current_theme();
    let label_color = ansi_fg(crate::tui::theme::info_label_color());
    let value_color = ansi_fg(theme.fg);
    let reset = ansi_reset();
    let label_w = 10usize;
    let value_w = width.saturating_sub(label_w + 2);
    format!(
        "{}{:>label_w$}{} {}{:<value_w$}{}",
        label_color,
        label,
        reset,
        value_color,
        printable(value)
            .replace('\n', " ")
            .chars()
            .take(value_w)
            .collect::<String>(),
        reset,
        label_w = label_w,
        value_w = value_w
    )
}

/// Simple word-wrap that respects display width.
fn wrap_line(line: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![line.to_string()];
    }
    let mut result = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;

    for ch in line.chars() {
        let ch_width = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
        if current_width + ch_width > width && !current.is_empty() {
            result.push(current);
            current = String::new();
            current_width = 0;
        }
        current.push(ch);
        current_width += ch_width;
    }

    if !current.is_empty() {
        result.push(current);
    }

    if result.is_empty() {
        result.push(String::new());
    }

    result
}

/// The input line as it is drawn. The text itself keeps its tabs and whatever
/// else was pasted; the terminal must not get to obey it.
fn wrap_line_input(line: &str, width: usize) -> Vec<String> {
    wrap_line(&printable(line).replace('\n', " "), width)
}

/// Calculate the number of display lines needed for the input text.
/// Handles newlines and Unicode width properly.
pub(crate) fn calculate_input_lines(text: &str, available_width: usize) -> usize {
    if text.is_empty() || available_width == 0 {
        return 1;
    }

    let mut total_lines = 0;
    for line in text.split('\n') {
        let wrapped = wrap_line_input(line, available_width);
        total_lines += wrapped.len().max(1);
    }

    total_lines.max(1)
}

/// Wrap input text into display lines, respecting newlines and Unicode width.
pub(crate) fn wrap_input_text(text: &str, max_width: usize) -> Vec<String> {
    if text.is_empty() || max_width == 0 {
        return vec![String::new()];
    }

    let mut lines = Vec::new();
    for line in text.split('\n') {
        let wrapped = wrap_line_input(line, max_width);
        for w in wrapped {
            lines.push(w);
        }
    }

    if lines.is_empty() {
        lines.push(String::new());
    }

    lines
}

/// Draw the input bar at the bottom — clean, no borders, full width.
/// Just a `>` prompt with the input text.
///
/// ANTI-FLICKER: no flush. Caller handles it at frame end.
pub fn draw_input_bar(
    out: &mut impl Write,
    app: &App,
    area: (u16, u16, u16, u16),
) -> io::Result<()> {
    let (x, y, width, height) = area;

    let gold = current_theme().accent_secondary;
    let muted = current_theme().muted;

    // Separator line
    let sep_full = if current_theme().is_neon() {
        crate::tui::theme::rule(width as usize, muted)
    } else {
        let sep = format!("{}─{}", ansi_fg(muted), ansi_reset());
        format!(
            "{}{}{}",
            sep,
            "─".repeat(width.saturating_sub(2) as usize),
            sep
        )
    };
    queue!(out, MoveTo(x, y), Print(&sep_full), ResetColor)?;

    if app.vim_mode {
        let mode = match app.vim_state.mode {
            crate::tui::vim_input::VimMode::Command => {
                format!(" :{} ", printable(&app.vim_state.command_buffer))
            }
            _ => format!(" {} ", app.vim_state.mode_indicator()),
        };
        let mode: String = mode.chars().take(width as usize).collect();
        queue!(
            out,
            MoveTo(x, y),
            SetForegroundColor(app.vim_state.mode_color()),
            Print(mode),
            ResetColor
        )?;
    }

    // Input prompt line(s)
    let prompt_fg = if current_theme().is_neon() {
        current_theme().accent
    } else {
        gold
    };
    let prompt = format!("{}>{} ", ansi_fg(prompt_fg), ansi_reset());
    let prompt_width = 2; // "> "
    let available_width = width.saturating_sub(prompt_width + 2) as usize; // +2 for margins

    if app.input.is_empty() {
        let placeholder = format!(
            "{}Type a message or command...{}",
            ansi_fg(muted),
            ansi_reset()
        );
        let line = format!("{}{}", prompt, placeholder);
        queue!(out, MoveTo(x + 1, y + 1), Print(&line), ResetColor)?;
    } else {
        // Wrap input text across multiple lines if needed
        let input_color = ansi_fg(current_theme().fg);
        let reset = ansi_reset();

        let wrapped = wrap_input_text(&app.input, available_width);
        for (row_idx, line_text) in wrapped.iter().enumerate() {
            let row_y = y + 1 + row_idx as u16;
            if row_y >= y + height {
                break; // Safety: don't overflow the allocated area
            }
            if row_idx == 0 {
                let line = format!("{}{}{}{}", prompt, input_color, line_text, reset);
                queue!(out, MoveTo(x + 1, row_y), Print(&line), ResetColor)?;
            } else {
                // Continuation lines: indent to align with first line of text
                let indent = "  ".to_string(); // match prompt width
                let line = format!("{}{}{}{}", indent, input_color, line_text, reset);
                queue!(out, MoveTo(x + 1, row_y), Print(&line), ResetColor)?;
            }
        }
    }

    // Clear any extra rows in the input area that weren't used by wrapped text
    let used_rows = if app.input.is_empty() {
        1
    } else {
        let wrapped = wrap_input_text(&app.input, available_width);
        wrapped.len().min(height.saturating_sub(1) as usize) as u16
    };
    for row in (1 + used_rows)..height {
        let row_y = y + row;
        queue!(
            out,
            MoveTo(x + 1, row_y),
            Print(" ".repeat(width.saturating_sub(2) as usize)),
            ResetColor,
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod printable_tests {
    use super::*;

    #[test]
    fn control_sequences_in_content_are_not_sent_to_the_terminal() {
        let hostile = "ok\u{1b}[2J\u{1b}]0;title\u{7}\tend\r\nnext";
        let shown = printable(hostile);
        assert!(
            !shown.chars().any(|c| c.is_control() && c != '\n'),
            "{shown:?}"
        );
        assert!(shown.contains("␛[2J") && shown.contains("end\nnext"));
        assert!(matches!(
            printable("plain\ntext"),
            std::borrow::Cow::Borrowed(_)
        ));
    }
}
