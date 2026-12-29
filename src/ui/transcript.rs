//! The scrollback transcript: a session header card, `› `-prefixed user turns,
//! markdown assistant turns, notices and errors. It stays pinned to the bottom
//! until the user scrolls back.

use crate::app::{App, Cell};
use crate::session::manager::WorkRecord;
use crate::ui::{markdown, selection::Row, status, theme, thinking};
use ratatui::prelude::*;
use std::collections::HashMap;
use unicode_width::UnicodeWidthStr;

/// Visible transcript rows and whether the workspace still appears in the header.
pub(super) fn visible(area: Rect, app: &App) -> (Vec<Row>, bool) {
    let width = area.width.max(20) as usize;
    let (mut lines, workspace_row, workspace_end) = all_rows(app, width);

    // Hand only the visible rows to the widget. Its own scroll offset is a
    // u16 and wrapped around past 65,535 lines, jumping to the wrong place.
    let height = area.height as usize;
    let end = lines
        .len()
        .saturating_sub(app.scroll_from_bottom)
        .max(height.min(lines.len()));
    lines.truncate(end);
    let start = end.saturating_sub(height);
    let workspace_visible = start <= workspace_row && end >= workspace_end;
    (lines.split_off(start), workspace_visible)
}

/// Every transcript row from the top of the header, and the rows where the
/// workspace status starts and ends.
fn all_rows(app: &App, width: usize) -> (Vec<Row>, usize, usize) {
    let mut lines: Vec<Row> = Vec::new();
    let inner = width.saturating_sub(4).min(56);
    let mut header = header_lines(app, inner);
    let workspace_row = header.len() + 1; // top border
    header.extend(status::workspace_header(app, inner));
    let workspace_end = header.len() + 1;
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
    let mut index = 0;
    while index < app.cells.len() {
        let cell = &app.cells[index];
        if let Cell::Work {
            record,
            expanded,
            children,
        } = cell
        {
            // A collapsed row skips its steps entirely: they are never laid out.
            let end = (index + 1 + *children).min(app.cells.len());
            let mut row = work_row(*record, *expanded, app.work_nav == Some(index), width);
            row.work = Some(index);
            lines.push(row);
            lines.push(Line::from("").into());
            if *expanded {
                for child in &app.cells[index + 1..end] {
                    let rows = cell_lines(child, width.saturating_sub(2), app, &mut call_names);
                    if !rows.is_empty() {
                        lines.extend(rows.into_iter().map(Row::indented));
                        lines.push(Line::from("").into());
                    }
                }
            }
            index = end;
            continue;
        }
        let before = lines.len();
        lines.extend(cell_lines(cell, width, app, &mut call_names));
        if lines.len() > before {
            lines.push(Line::from("").into());
        }
        index += 1;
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
    (lines, workspace_row, workspace_end)
}

/// Toggle a work row from a click. Lines are added or removed only below it,
/// so the scroll moves by that many lines and the row keeps its screen row.
pub(crate) fn click_work(app: &mut App, area: Rect, index: usize) {
    let width = area.width.max(20) as usize;
    let height = area.height as usize;
    let before = all_rows(app, width).0.len();
    let top = before.saturating_sub(height).saturating_sub(app.scroll_from_bottom);
    app.toggle_work(index);
    let after = all_rows(app, width).0.len();
    app.scroll_from_bottom = after.saturating_sub(height + top);
}

/// Scroll so the chosen work row is on screen. A row that is already
/// visible leaves the view where it is.
pub(crate) fn reveal_work(app: &mut App, area: Rect) {
    let Some(index) = app.work_nav else {
        return;
    };
    let width = area.width.max(20) as usize;
    let (rows, _, _) = all_rows(app, width);
    let Some(row) = rows.iter().position(|row| row.work == Some(index)) else {
        return;
    };
    let total = rows.len();
    let height = area.height as usize;
    let end = total
        .saturating_sub(app.scroll_from_bottom)
        .max(height.min(total));
    let start = end.saturating_sub(height);
    if (start..end).contains(&row) {
        return;
    }
    let target = row.saturating_sub(1).min(total.saturating_sub(height));
    app.scroll_from_bottom = total.saturating_sub(target + height);
}

/// `Worked for 27m 11s ›` (`⌄` when expanded), with the local completion time
/// right-aligned when both fit on the row.
fn work_row(record: WorkRecord, expanded: bool, selected: bool, width: usize) -> Row {
    let style = if selected {
        Style::new().fg(theme::ACCENT).bold()
    } else {
        theme::dim()
    };
    let mark = if expanded { "⌄" } else { "›" };
    let left = format!(
        "Worked for {} {mark}",
        theme::fmt_elapsed(record.elapsed_ms / 1000)
    );
    let stamp = local_stamp(record.finished_at);
    let gap = width.saturating_sub(left.width() + stamp.width());
    let text = if gap >= 2 && !stamp.is_empty() {
        format!("{left}{}{stamp}", " ".repeat(gap))
    } else {
        left
    };
    Line::from(Span::styled(text, style)).into()
}

/// The local time of a unix timestamp, as `12/25 9:24 AM`.
fn local_stamp(unix_secs: u64) -> String {
    #[cfg(any(unix, windows))]
    if let Some((month, day, hour, minute)) = local_parts(unix_secs) {
        return format_stamp(month, day, hour, minute);
    }
    String::new()
}

fn format_stamp(month: u32, day: u32, hour: u32, minute: u32) -> String {
    let meridiem = if hour < 12 { "AM" } else { "PM" };
    let hour12 = match hour % 12 {
        0 => 12,
        other => other,
    };
    format!("{month}/{day} {hour12}:{minute:02} {meridiem}")
}

#[cfg(any(unix, windows))]
fn local_parts(unix_secs: u64) -> Option<(u32, u32, u32, u32)> {
    let time = libc::time_t::try_from(unix_secs).ok()?;
    // SAFETY: both pointers are valid for the call. Only read tm on success.
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    unsafe {
        #[cfg(unix)]
        if libc::localtime_r(&time, tm.as_mut_ptr()).is_null() {
            return None;
        }
        #[cfg(windows)]
        if libc::localtime_s(tm.as_mut_ptr(), &time) != 0 {
            return None;
        }
        let tm = tm.assume_init();
        Some((
            tm.tm_mon as u32 + 1,
            tm.tm_mday as u32,
            tm.tm_hour as u32,
            tm.tm_min as u32,
        ))
    }
}

/// The `>_< chatTUI (vX)` card shown at the top of every session.
fn header_lines(app: &App, inner: usize) -> Vec<Line<'static>> {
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

    vec![
        Line::from(title),
        Line::from(""),
        Line::from(provider_line),
        Line::from(model_line),
    ]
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
                    vec![Span::styled(
                        theme::reveal_hidden(&theme::clamp_text(text, 600)).into_owned(),
                        style,
                    )],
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
                vec![Span::raw(
                    theme::reveal_hidden(&theme::clamp_text(text, 400)).into_owned(),
                )],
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
        // Drawn by `all_rows`, with its steps.
        Cell::Work { .. } => Vec::new(),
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
                    .render(frame, area, || visible(area, app).0);
            })
            .unwrap();
        terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect()
    }

    #[test]
    fn the_header_never_implies_the_current_directory_is_a_workspace() {
        let app = App::new(Config::default(), SessionManager::for_tests());
        let text = screen(&app);
        for part in [
            "No workspace",
            "/sandbox <path>",
            "Ask First",
            "All tools off",
        ] {
            assert!(text.contains(part), "{part} missing from {text}");
        }
        assert!(!text.contains("directory:") && !text.contains("sandbox: on"));
    }

    #[test]
    fn sandbox_diagnostics_reveal_controls_in_paths_and_failure_messages() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.sandbox.config.workspace_root = "/tmp/a\u{202E}b".into();
        app.sandbox.shell =
            crate::sandbox::os_isolation::ShellStatus::Blocked("fault\x1b[2J".into());
        app.composer = "/sandbox".into();
        app.submit();
        let text = screen(&app);
        assert!(
            text.contains(r"a\u{202E}b") && text.contains(r"fault\u{1B}[2J"),
            "{text}"
        );
        assert!(!text.contains(['\u{202E}', '\x1b']));
    }

    #[test]
    fn header_shows_effective_access_without_backend_details() {
        use crate::sandbox::os_isolation::ShellStatus;
        use crate::sandbox::permissions::PermissionMode;
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.sandbox.config.workspace_root = "/tmp/project".into();
        for (state, expected) in [
            (ShellStatus::Unchecked, "Shell unchecked"),
            (
                ShellStatus::Blocked("Bubblewrap failed".into()),
                "Shell blocked",
            ),
            (
                ShellStatus::Available {
                    network_error: None,
                },
                "Shell offline by default",
            ),
            (
                ShellStatus::Available {
                    network_error: Some("private".into()),
                },
                "Shell offline only",
            ),
            (ShellStatus::FullAccess, "Full Access · ask every time"),
        ] {
            app.sandbox.shell = state;
            let text = screen(&app);
            assert!(
                text.contains("/tmp/project") && text.contains("Ask First"),
                "{text}"
            );
            assert!(text.contains(expected), "{expected} missing from {text}");
            assert!(!text.contains("Bubblewrap") && !text.contains("private"));
        }
        app.sandbox.set_mode(PermissionMode::ReadOnly);
        assert!(screen(&app).contains("Read Only · Shell disabled"));
        app.sandbox.set_mode(PermissionMode::Auto);
        app.sandbox.agent_enabled = false;
        assert!(screen(&app).contains("Auto · Agent off · all tools off"));
    }

    #[test]
    fn narrow_header_shows_the_folder_and_wraps_the_shell_state() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.sandbox.config.workspace_root = "/tmp/long-path/工程".into();
        app.sandbox.shell = crate::sandbox::os_isolation::ShellStatus::FullAccess;
        let lines = status::workspace_header(&app, 16);
        let text = lines
            .iter()
            .map(Line::to_string)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            text.contains("工程") && text.contains("Ask First"),
            "{text}"
        );
        assert!(
            text.contains("Full Access") && text.contains("every time"),
            "{text}"
        );
        for line in &lines {
            assert!(theme::line_width(line) <= 16, "{line}");
        }
    }

    #[test]
    fn workspace_status_stays_visible_after_the_header_scrolls_away() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.sandbox.config.workspace_root = "/workspace/project".into();
        app.cells = (0..24).map(|n| Cell::Notice(format!("note {n}"))).collect();
        for (height, offset) in [(14, 0), (14, 10), (8, usize::MAX)] {
            let mut terminal = Terminal::new(TestBackend::new(80, height)).unwrap();
            app.scroll_from_bottom = offset;
            terminal
                .draw(|frame| crate::ui::render(frame, &app, &mut Default::default()))
                .unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert_eq!(text.contains(">_< chatTUI"), height == 8, "{text}");
            assert!(
                text.contains("/workspace/project · Ask First · Shell"),
                "{text}"
            );
        }
    }

    /// Every row of a drawn frame, untrimmed so column positions stay visible.
    fn rows_text(app: &App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let mut selection = crate::ui::selection::Selection::default();
        terminal
            .draw(|frame| crate::ui::render(frame, app, &mut selection))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect()
    }

    #[test]
    fn a_finished_work_row_hides_its_steps_until_it_is_expanded() {
        use crate::session::manager::WorkRecord;
        let record = WorkRecord {
            elapsed_ms: 1_631_000,
            finished_at: 1_766_654_640,
        };
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.cells = vec![
            Cell::User("ask".into()),
            Cell::Work {
                record,
                expanded: false,
                children: 2,
            },
            Cell::Notice("step note".into()),
            Cell::ToolCall {
                name: "list_files".into(),
                args: "{}".into(),
                id: "c1".into(),
            },
            Cell::Assistant("final answer".into()),
        ];
        let collapsed = rows_text(&app, 60, 30);
        click_work(&mut app, Rect::new(0, 0, 60, 26), 1);
        assert_eq!(app.scroll_from_bottom, 0, "short transcripts stay at the bottom");
        click_work(&mut app, Rect::new(0, 0, 60, 26), 1);
        assert!(
            collapsed
                .iter()
                .any(|row| row.trim_end().starts_with("Worked for 27m 11s ›")),
            "{collapsed:?}"
        );
        assert!(!collapsed.iter().any(|row| row.contains("step note")));
        assert!(!collapsed.iter().any(|row| row.contains("List .")));
        assert!(collapsed.iter().any(|row| row.contains("final answer")));

        app.toggle_work(1);
        let expanded = rows_text(&app, 60, 30);
        assert!(
            expanded
                .iter()
                .any(|row| row.trim_end().starts_with("Worked for 27m 11s ⌄")),
            "{expanded:?}"
        );
        assert!(
            expanded.iter().any(|row| row.trim_end() == "  • step note"),
            "{expanded:?}"
        );
        assert!(expanded.iter().any(|row| row.contains("List .")));
        assert!(expanded.iter().any(|row| row.contains("final answer")));
    }

    #[test]
    fn live_work_keeps_the_existing_transcript_until_completion() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.cells.push(Cell::User("ask".into()));
        app.begin_work();
        app.note_work_tools();
        app.cells.push(Cell::Notice("step note".into()));
        let rows = rows_text(&app, 60, 30);
        assert!(rows.iter().any(|row| row.contains("step note")));
        assert!(!rows.iter().any(|row| row.contains("Working for") || row.contains("Worked for")));
    }

    #[test]
    fn the_work_row_ends_with_the_local_completion_time_when_it_fits() {
        use crate::session::manager::WorkRecord;
        let finished_at = 1_766_654_640;
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.cells = vec![Cell::Work {
            record: WorkRecord {
                elapsed_ms: 5_000,
                finished_at,
            },
            expanded: false,
            children: 0,
        }];
        let stamp = local_stamp(finished_at);
        let rows = rows_text(&app, 40, 10);
        let row = rows
            .iter()
            .find(|row| row.contains("Worked for 5s"))
            .expect("work row");
        assert_eq!(row.chars().count(), 40, "{row:?}");
        assert!(row.ends_with(&stamp), "{row:?} should end with {stamp:?}");

        let narrow = rows_text(&app, 24, 10);
        let row = narrow
            .iter()
            .find(|row| row.contains("Worked for 5s"))
            .expect("narrow work row");
        assert!(!row.contains(&stamp), "{row:?}");
        assert!(row.trim_end().ends_with('›'), "{row:?}");
    }

    #[test]
    fn stamps_read_month_day_and_a_twelve_hour_clock() {
        assert_eq!(format_stamp(12, 25, 9, 24), "12/25 9:24 AM");
        assert_eq!(format_stamp(1, 2, 0, 5), "1/2 12:05 AM");
        assert_eq!(format_stamp(12, 31, 12, 0), "12/31 12:00 PM");
        assert_eq!(format_stamp(12, 25, 21, 7), "12/25 9:07 PM");
    }

    #[test]
    fn invalid_work_timestamp_is_omitted() {
        assert!(local_stamp(u64::MAX).is_empty());
    }

    #[test]
    fn clicking_a_work_row_keeps_it_on_the_same_screen_row() {
        use crate::session::manager::WorkRecord;
        let record = WorkRecord {
            elapsed_ms: 90_000,
            finished_at: 0,
        };
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.cells = (0..12).map(|n| Cell::Notice(format!("note {n}"))).collect();
        app.cells.push(Cell::Work {
            record,
            expanded: false,
            children: 2,
        });
        app.cells.push(Cell::Notice("step one".into()));
        app.cells.push(Cell::Notice("step two".into()));
        app.cells.push(Cell::Assistant("tail".into()));
        let before = rows_text(&app, 40, 30);
        app.work_nav = Some(12);
        let browsing = rows_text(&app, 40, 30);
        assert!(browsing.last().unwrap().contains("Esc"));
        app.work_nav = None;
        let y = before
            .iter()
            .position(|row| row.contains("Worked for 1m 30s"))
            .expect("work row");

        click_work(&mut app, Rect::new(0, 0, 40, 30), 12);
        assert!(matches!(app.cells[12], Cell::Work { expanded: true, .. }));
        let after = rows_text(&app, 40, 30);
        assert_eq!(
            after.iter().position(|row| row.contains("Worked for 1m 30s")),
            Some(y)
        );
        assert!(after.iter().any(|row| row.contains("step one")));
    }

    #[test]
    fn keyboard_browsing_scrolls_a_selected_work_row_into_view() {
        use crate::session::manager::WorkRecord;
        let record = WorkRecord {
            elapsed_ms: 90_000,
            finished_at: 0,
        };
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.cells = vec![Cell::Work {
            record,
            expanded: false,
            children: 0,
        }];
        app.cells
            .extend((0..80).map(|n| Cell::Notice(format!("note {n}"))));
        app.work_nav = Some(0);
        assert!(!rows_text(&app, 40, 20)
            .iter()
            .any(|row| row.contains("Worked for")));
        reveal_work(&mut app, Rect::new(0, 0, 40, 16));
        assert!(rows_text(&app, 40, 20)[1].contains("Worked for"));
        assert!(rows_text(&app, 40, 20)
            .iter()
            .any(|row| row.contains("Worked for 1m 30s")));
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
        app.cells.insert(0, Cell::Work {
            record: WorkRecord { elapsed_ms: 3000, finished_at: 0 },
            expanded: false,
            children: 0,
        });
        app.work_nav = Some(0);
        reveal_work(&mut app, Rect::new(0, 0, 80, 20));
        assert!(app.scroll_from_bottom > 65_535);
        app.scroll_from_bottom = 0;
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
        app.scroll_from_bottom = usize::MAX;
        assert!(screen(&app).contains("chatTUI"));
    }
}
