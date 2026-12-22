//! The scrollback transcript: a session header card, `› `-prefixed user turns,
//! markdown assistant turns, notices and errors. It stays pinned to the bottom
//! until the user scrolls back.

use crate::app::{App, Cell};
use crate::ui::{markdown, selection::Row, theme, thinking};
use ratatui::prelude::*;
use std::collections::HashMap;
use std::sync::OnceLock;

pub(super) fn visible(area: Rect, app: &App) -> Vec<Row> {
    let width = area.width.max(20) as usize;
    let mut lines: Vec<Row> = Vec::new();
    let header = header_lines(app, width.saturating_sub(4));
    for line in theme::with_border(header) {
        lines.push(if line.spans.len() == 1 {
            Row::decoration(line)
        } else {
            Row::inset(line, 1, 1, false)
        });
    }
    lines.push(Line::from("").into());

    // Pair tool results with the call that produced them so results can be
    // rendered compactly (a successful read needs no row at all).
    // The latest call seen with each id wins, as a result follows its call.
    let mut call_names: HashMap<&str, &str> = HashMap::new();
    for cell in &app.cells {
        let before = lines.len();
        lines.extend(cell_lines(cell, width, app, &mut call_names));
        if lines.len() > before {
            lines.push(Line::from("").into());
        }
    }
    let (reasoning, answer) = app.live_output();
    if !reasoning.is_empty() {
        let open = app.streaming && answer.trim().is_empty();
        lines.extend(thinking::render_segment(
            &reasoning,
            width,
            open,
            app.show_thinking,
            app.reasoning_secs,
            app.elapsed_ms(),
        ));
        lines.push(Line::from("").into());
    }
    if !answer.trim().is_empty() {
        lines.extend(markdown::render(answer, width));
        lines.push(Line::from("").into());
    }

    // Hand only the visible rows to the widget. Its own scroll offset is a
    // u16 and wrapped around past 65,535 lines, jumping to the wrong place.
    let height = area.height as usize;
    let end = lines
        .len()
        .saturating_sub(app.scroll_from_bottom as usize)
        .max(height.min(lines.len()));
    lines.truncate(end);
    lines.split_off(end.saturating_sub(height))
}

/// The `>_< chatTUI (vX)` card shown at the top of every session.
fn header_lines(app: &App, max_inner: usize) -> Vec<Line<'static>> {
    let inner = max_inner.min(56);
    let title = vec![
        Span::styled(">_< ", theme::dim()),
        Span::styled("chatTUI", Style::new().bold()),
        Span::styled(" ", theme::dim()),
        Span::styled(format!("(v{})", crate::app::VERSION), theme::dim()),
    ];
    let provider_name = app.active_provider_name();
    let mut provider_line = vec![
        Span::styled("provider: ", theme::dim()),
        Span::styled(provider_name.clone(), Style::new().bold()),
    ];
    let prov_hint_w = "   /provider to change".len();
    if inner > "provider: ".len() + provider_name.len() + prov_hint_w {
        provider_line.push(Span::styled("   ", theme::dim()));
        provider_line.push(Span::styled("/provider", Style::new().fg(theme::ACCENT)));
        provider_line.push(Span::styled(" to change", theme::dim()));
    }
    let mut model_line = vec![
        Span::styled("model: ", theme::dim()),
        Span::styled(app.model_label().to_owned(), Style::new().fg(theme::ACCENT)),
    ];
    let hint_w = "   /model to change".len();
    if !app.config.model.is_empty() && inner > "model: ".len() + app.config.model.len() + hint_w {
        model_line.push(Span::styled("   ", theme::dim()));
        model_line.push(Span::styled("/model", Style::new().fg(theme::ACCENT)));
        model_line.push(Span::styled(" to change", theme::dim()));
    }
    let dir_label = "directory: ";
    let dir = theme::display_path(&current_dir(), inner.saturating_sub(dir_label.len()));
    let dir_line = vec![Span::styled(dir_label, theme::dim()), Span::raw(dir)];

    let sandbox_label = "sandbox: ";
    let (sandbox_status, sandbox_color) = if !app.config.sandbox.enabled {
        ("off".to_string(), Color::DarkGray)
    } else if app.sandbox.has_target() {
        (
            format!(
                "on ({})",
                theme::display_path(
                    app.sandbox.config.workspace_root.to_string_lossy().as_ref(),
                    30,
                )
            ),
            Color::Green,
        )
    } else {
        ("no target ".to_string(), Color::Yellow)
    };
    let sandbox_line = vec![
        Span::styled(sandbox_label, theme::dim()),
        Span::styled(sandbox_status, Style::new().fg(sandbox_color)),
    ];

    vec![
        Line::from(title),
        Line::from(""),
        Line::from(provider_line),
        Line::from(model_line),
        Line::from(dir_line),
        Line::from(sandbox_line),
    ]
}

/// The app never changes its working directory, so it is read once
/// instead of on every frame.
fn current_dir() -> String {
    static DIR: OnceLock<String> = OnceLock::new();
    DIR.get_or_init(|| {
        std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "?".into())
    })
    .clone()
}

/// One compact activity row per tool call. The full arguments stay in the
/// model's history, but the transcript shows only what the user needs:
/// `Read src/main.rs · lines 1-250`, `Edit src/app.js · +2 -1`, …
fn tool_call_lines(name: &str, args: &str, id: &str, width: usize) -> Vec<Row> {
    let args_v = serde_json::from_str::<serde_json::Value>(args).ok();
    let path = args_v
        .as_ref()
        .and_then(|v| v["path"].as_str())
        .unwrap_or("?")
        .to_string();
    let summary = match name {
        "read_file" => {
            let offset = args_v
                .as_ref()
                .and_then(|v| v["offset"].as_u64())
                .unwrap_or(1)
                .max(1);
            let limit = args_v
                .as_ref()
                .and_then(|v| v["limit"].as_u64())
                .map(|v| v as usize)
                .unwrap_or(crate::sandbox::DEFAULT_READ_LIMIT)
                .clamp(1, crate::sandbox::MAX_READ_LIMIT);
            format!(
                "Read {path} · lines {offset}-{}",
                offset.saturating_add(limit as u64 - 1)
            )
        }
        "edit_file" => {
            let added = args_v
                .as_ref()
                .and_then(|v| v["new_string"].as_str())
                .map(|s| s.lines().count())
                .unwrap_or(0);
            let removed = args_v
                .as_ref()
                .and_then(|v| v["old_string"].as_str())
                .map(|s| s.lines().count())
                .unwrap_or(0);
            format!("Edit {path} · +{added} -{removed}")
        }
        "list_files" => format!("List {}", if path == "?" { ".".into() } else { path }),
        "web_search" | "fetch_url" => crate::tools::web::WebRequest::parse(name, args)
            .map(|request| format!("{}: {}", request.action(), request.argument()))
            .unwrap_or_else(|_| format!("{name}: invalid arguments")),
        "bash" => {
            let cmd = args_v
                .as_ref()
                .and_then(|v| v["command"].as_str())
                .unwrap_or("?");
            format!("$ {}", theme::clamp_text(&cmd.replace('\n', " "), 120))
        }
        _ => name.to_string(),
    };
    vec![tool_call_row(&summary, id, width)]
}

fn tool_call_row(summary: &str, id: &str, width: usize) -> Row {
    let header_style = Style::new().fg(Color::Yellow).bold();
    Line::from(vec![
        Span::styled("🔧 ", header_style),
        Span::styled(
            theme::clamp_text(summary, width.saturating_sub(18).max(20)),
            header_style,
        ),
        Span::styled(format!(" [{}]", short_id(id)), theme::dim()),
    ])
    .into()
}

/// First 12 characters of a tool-call id (char-safe, unlike a byte slice).
fn short_id(id: &str) -> String {
    id.chars().take(12).collect()
}

/// Compact result row. Successful reads render nothing at all — the call
/// row already said what was read, and the content is for the model's
/// history, not the user's screen. Everything else shows its first line
/// (write/edit results are one-line stats); errors keep a few lines so
/// they stay diagnosable.
fn tool_result_lines(
    id: &str,
    content: &str,
    is_error: bool,
    width: usize,
    call_name: Option<&str>,
) -> Vec<Row> {
    if !is_error && call_name == Some("read_file") {
        return Vec::new();
    }
    let (icon, style) = if is_error {
        ("❌ ", Style::new().fg(theme::ERROR_COLOR))
    } else {
        ("✓ ", Style::new().fg(Color::Green))
    };

    let total = content.lines().count();
    let first = content.lines().next().unwrap_or("(no output)");
    let mut lines = vec![Line::from(vec![
        Span::styled(icon, style),
        Span::styled(
            theme::clamp_text(first, width.saturating_sub(18).max(20)),
            style,
        ),
        Span::styled(format!(" [{}]", short_id(id)), theme::dim()),
    ])
    .into()];

    // Errors stay a bit more verbose so they remain diagnosable.
    let keep: usize = if is_error { 4 } else { 1 };
    for line in content.lines().skip(1).take(keep.saturating_sub(1)) {
        lines.extend(Row::wrapped(
            theme::wrap_styled(
                vec![Span::styled(theme::clamp_text(line, 500), theme::dim())],
                width,
                Span::raw("  "),
                Span::raw("  "),
            ),
            false,
        ));
    }
    if total > keep {
        lines.push(
            Line::from(Span::styled(
                format!("  … ({} more lines)", total - keep),
                theme::dim(),
            ))
            .into(),
        );
    }
    lines
}

fn cell_lines<'a>(
    cell: &'a Cell,
    width: usize,
    app: &App,
    call_names: &mut HashMap<&'a str, &'a str>,
) -> Vec<Row> {
    match cell {
        Cell::User(text) => {
            let mut rows = Vec::new();
            for (i, line) in theme::clamp_text(text, 2000).split('\n').enumerate() {
                let prefix = if i == 0 {
                    theme::user_prefix()
                } else {
                    Span::raw("  ")
                };
                let wrapped = theme::wrap_styled(
                    vec![Span::raw(line.replace('\t', "    "))],
                    width,
                    prefix,
                    Span::raw("  "),
                );
                rows.extend(Row::wrapped(wrapped, false));
            }
            rows
        }
        Cell::Assistant(text) => markdown::render(text, width),
        Cell::Reasoning(text, secs) => {
            thinking::render_segment(text, width, false, app.show_thinking, *secs, 0)
        }
        Cell::Error(text) => {
            let style = Style::new().fg(theme::ERROR_COLOR);
            Row::wrapped(
                theme::wrap_styled(
                    vec![Span::styled(theme::clamp_text(text, 600), style)],
                    width,
                    Span::styled("⚠ ", style),
                    Span::styled("  ", style),
                ),
                false,
            )
            .collect()
        }
        Cell::Notice(text) => Row::wrapped(
            theme::wrap_styled(
                vec![Span::raw(theme::clamp_text(text, 400))],
                width,
                Span::styled("• ", Style::new().fg(theme::ACCENT)),
                Span::raw("  "),
            ),
            false,
        )
        .collect(),
        Cell::ToolCall { name, args, id } => {
            call_names.insert(id, name);
            tool_call_lines(name, args, id, width)
        }
        Cell::Write { path, lines, id } => {
            call_names.insert(id, "write_file");
            vec![tool_call_row(
                &format!("Write {path} · {lines} lines"),
                id,
                width,
            )]
        }
        Cell::ToolResult {
            id,
            content,
            is_error,
        } => tool_result_lines(
            id,
            content,
            *is_error,
            width,
            call_names.get(id.as_str()).copied(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::session::manager::SessionManager;
    use ratatui::backend::TestBackend;

    fn screen(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(60, 8)).unwrap();
        terminal
            .draw(|frame| {
                let area = frame.area();
                crate::ui::selection::Selection::default()
                    .render(frame, area, || visible(area, app));
            })
            .unwrap();
        terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect()
    }

    #[test]
    fn maximum_read_offset_does_not_overflow_the_display_range() {
        let args = serde_json::json!({"path":"x", "offset":u64::MAX, "limit":2});
        let rows = tool_call_lines("read_file", &args.to_string(), "r", 100);
        assert!(rows[0]
            .line
            .to_string()
            .contains(&format!("{}-{}", u64::MAX, u64::MAX)));
    }

    #[test]
    fn a_transcript_longer_than_65535_lines_still_shows_its_end_and_scrolls() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        // Each notice takes two rows: ~140,000 rows in total.
        app.cells = (0..70_000).map(|n| Cell::Notice(format!("note {n}"))).collect();
        assert!(screen(&app).contains("note 69999"));
        app.scroll_from_bottom = 20;
        let scrolled = screen(&app);
        assert!(scrolled.contains("note 69989"), "{scrolled}");
        assert!(!scrolled.contains("note 69999"));
    }

    #[test]
    fn scrolling_past_the_top_shows_the_top_not_an_empty_screen() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.cells = (0..20).map(|n| Cell::Notice(format!("note {n}"))).collect();
        app.scroll_from_bottom = u16::MAX;
        assert!(screen(&app).contains("chatTUI"));
    }
}
