//! Full-screen overlays: the keyboard-shortcuts popup (`?` / `/help`) and the
//! conversation-history picker (`/history`). Both are dim rounded
//! cards centered over the interface — as is the tool-approval prompt.

use crate::app::{App, Overlay};
use crate::sandbox::permissions::PermissionMode;
use crate::sandbox::Review;
use crate::ui::theme::{self, hidden, reveal_hidden};
use ratatui::prelude::*;
use ratatui::widgets::{Clear, Paragraph};
use std::borrow::Cow;
use unicode_segmentation::UnicodeSegmentation;

pub fn render(frame: &mut Frame, area: Rect, app: &App, overlay: Overlay) {
    match overlay {
        Overlay::Shortcuts => shortcuts(frame, area),
        Overlay::History { selected } => history(frame, area, app, selected),
        Overlay::Code { selected } => code(frame, area, app, selected),
        Overlay::Models { selected } => models(frame, area, app, selected),
        Overlay::Providers { selected } => providers(frame, area, app, selected),
        Overlay::Effort { selected } => effort(frame, area, app, selected),
        Overlay::Permissions { selected } => permissions(frame, area, app, selected),
    }
}

fn shortcuts(frame: &mut Frame, area: Rect) {
    let rows = [
        ("enter", "send message"),
        ("esc", "close popup · interrupt stream"),
        ("ctrl+backspace", "delete previous word"),
        ("ctrl+g", "copy code blocks"),
        ("left drag", "copy transcript on release"),
        ("ctrl+r", "show / hide model reasoning"),
        ("ctrl+o", "browse work: up / down, enter expands"),
        ("pgup / pgdn / wheel", "scroll transcript"),
        ("up / down", "prompt history"),
        ("← / →", "move cursor · ctrl jumps words"),
        ("alt+enter", "newline in composer"),
        ("ctrl+c ×2", "quit"),
    ];
    let key_w = rows.iter().map(|(key, _)| key.len()).max().unwrap_or(0);

    let mut lines = vec![Line::from(Span::styled(
        "Keyboard shortcuts",
        Style::new().bold(),
    ))];
    // Keep the approval keys and all commands in view on an 80x24 terminal.
    let compact = usize::from(area.height) < rows.len() + crate::app::SLASH_COMMANDS.len() + 8;
    if compact {
        for line in [
            "enter send · alt+enter newline · esc close or interrupt · ctrl+c ×2 quit",
            "ctrl+backspace delete word · ctrl+g copy code · ctrl+r reasoning · ctrl+o work · left drag copy",
            "pgup / pgdn / wheel scroll · ↑ ↓ prompt history · ctrl+← → move by word",
        ] {
            lines.push(Line::styled(line, theme::dim()));
        }
    } else {
        lines.push(Line::from(""));
        for (key, desc) in rows {
            lines.push(Line::from(vec![
                Span::raw(format!("{key:<key_w$}  ")),
                Span::styled(desc, theme::dim()),
            ]));
        }
    }
    lines.push(Line::from(
        "y once · n deny · f allow edits to this file for this chat · Tab page",
    ));
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Slash commands",
        Style::new().bold(),
    )));
    if !compact {
        lines.push(Line::from(""));
    }
    for command in crate::app::SLASH_COMMANDS {
        lines.push(Line::from(vec![
            Span::styled(
                format!("{:<key_w$}  ", command.name),
                Style::new().fg(theme::ACCENT),
            ),
            Span::styled(command.desc, theme::dim()),
        ]));
    }
    render_card(frame, area, lines);
}

pub fn review_fits(area: Rect) -> bool {
    area.width >= 16 && area.height >= 3
}

/// Render the same reviewed action that will be checked again at execution.
pub fn approval(frame: &mut Frame, area: Rect, review: &Review, page: usize) {
    let compact = area.width < 40 || area.height < 8;
    let width = usize::from(area.width)
        .saturating_sub(if compact { 0 } else { 4 })
        .min(100);
    let height = usize::from(area.height).saturating_sub(if compact { 0 } else { 2 });
    if !review_fits(area) {
        frame.render_widget(Clear, area);
        frame.render_widget(Paragraph::new("Resize to review"), area);
        return;
    }
    let lines = approval_lines(review, width, height, page);
    if compact {
        frame.render_widget(Clear, area);
        frame.render_widget(Paragraph::new(lines), area);
    } else {
        render_card(frame, area, lines);
    }
}

fn approval_lines(
    review: &Review,
    width: usize,
    height: usize,
    mut page: usize,
) -> Vec<Line<'static>> {
    let mut fields: Vec<(&str, &str)> = Vec::new();
    let mut warnings = Vec::new();
    let mut warn = |message: &'static str| {
        warnings.extend(theme::wrap_styled(
            vec![Span::raw(message)],
            width,
            Span::styled("! ", Style::new().fg(Color::Yellow).bold()),
            Span::raw("  "),
        ));
    };
    let hunk;
    let mut heading_color = Color::Yellow;
    let (title, short) = match review {
        Review::File {
            path,
            before,
            after,
            edit,
        } => {
            fields.push(("File ", path));
            let (line, removed, added) =
                changed_lines(before.as_deref().unwrap_or_default(), after);
            if removed.is_empty() && added.is_empty() {
                fields.push((
                    "",
                    if before.is_some() {
                        "No content changes"
                    } else {
                        "Empty file"
                    },
                ));
            } else {
                hunk = format!("@@ line {line} @@");
                fields.extend([("", hunk.as_str()), ("- ", removed), ("+ ", added)]);
            }
            if *edit {
                ("Edit this file?", "Edit file?")
            } else if before.is_some() {
                ("Replace this file?", "Replace?")
            } else {
                ("Create this file?", "Create?")
            }
        }
        Review::Shell {
            command,
            cwd,
            reason,
            full_access,
        } => {
            let heading = if *full_access {
                heading_color = theme::ERROR_COLOR;
                warn("Unrestricted shell. It can read and change your files and use the network.");
                ("Full Access for one command?", "Full Access?")
            } else {
                warn("The command and its child processes can change workspace files.");
                if reason.is_some() {
                    ("Allow network access for this command?", "Network access?")
                } else {
                    ("Run this command offline?", "Run offline?")
                }
            };
            fields.push(("In ", cwd));
            fields.push(("$ ", command));
            if let Some(reason) = reason {
                warn(if *full_access {
                    "The command and its child processes can contact any host."
                } else {
                    "They can contact any host."
                });
                fields.push(("", "Model reason (untrusted)"));
                fields.push(("> ", reason));
            }
            heading
        }
        Review::Web {
            recipient,
            argument,
            search,
        } => {
            fields.push(("To ", recipient));
            fields.push(("→ ", argument));
            if *search {
                ("Send this search query?", "Search web?")
            } else {
                ("Fetch this URL?", "Fetch URL?")
            }
        }
    };
    let grant = matches!(review, Review::File { edit: true, .. });
    let mut lines = vec![Line::from(Span::styled(
        if title.len() <= width { title } else { short },
        Style::new().fg(heading_color).bold(),
    ))];
    // Reserve room for keys and a page hint. Stop after one row of lookahead,
    // so opening a large replacement doesn't lay out the entire file.
    let limit = height.saturating_sub(3 + usize::from(grant)).clamp(1, 16);
    let rows = || {
        warnings
            .iter()
            .cloned()
            .chain(
                fields
                    .iter()
                    .flat_map(|&(label, text)| review_rows(label, text, width)),
            )
            .peekable()
    };
    let mut body = rows();
    let skipped = body.by_ref().take(page.saturating_mul(limit)).count();
    if body.peek().is_none() {
        page %= skipped.div_ceil(limit).max(1);
        body = rows();
        body.by_ref().take(page * limit).count();
    }
    lines.extend(body.by_ref().take(limit));
    let more = body.peek().is_some();
    if (more || page > 0) && height >= 4 + usize::from(grant) {
        let hint = if more { "next" } else { "first" };
        let label = if width >= 20 { "page " } else { "" };
        lines.push(Line::from(Span::styled(
            format!("Tab {hint} · {label}{}", page + 1),
            theme::dim(),
        )));
    }
    if grant && height >= 4 {
        lines.push(Line::from(Span::styled(
            match width {
                42.. => "[f] Allow edits to this file for this chat",
                25.. => "[f] Edit file this chat",
                _ => "f file for chat",
            },
            Style::new().fg(theme::ACCENT),
        )));
    }
    let keys = match width {
        _ if grant && height == 3 => "y n f Tab Esc",
        _ if height < 4 + usize::from(grant) => "y n Tab Esc",
        41.. => "[y] Allow once  [n] Deny  [Esc] Interrupt",
        24.. => "y once  n deny  Esc stop",
        _ => "y n Tab Esc",
    };
    lines.push(Line::from(Span::styled(keys, Style::new().bold())));
    lines
}

/// One contiguous hunk, with unchanged lines trimmed at both ends. Include
/// line endings when comparing so even a missing final newline is visible.
fn changed_lines<'a>(mut old: &'a str, mut new: &'a str) -> (usize, &'a str, &'a str) {
    let mut first = 1;
    for (a, b) in old.split_inclusive('\n').zip(new.split_inclusive('\n')) {
        if a != b {
            break;
        }
        first += 1;
        old = &old[a.len()..];
        new = &new[b.len()..];
    }
    for (a, b) in old
        .split_inclusive('\n')
        .rev()
        .zip(new.split_inclusive('\n').rev())
    {
        if a != b {
            break;
        }
        old = &old[..old.len() - a.len()];
        new = &new[..new.len() - b.len()];
    }
    (first, old, new)
}

/// Hard-wrap by grapheme without tokenizing, trimming or collapsing spaces.
/// Underlined escapes distinguish real control characters from literal text.
fn review_rows<'a>(
    label: &'static str,
    text: &'a str,
    width: usize,
) -> impl Iterator<Item = Line<'static>> + 'a {
    // A single grapheme may contain many invisible Unicode tags. Wrap each
    // escape separately so even such a sequence can be reviewed in full.
    let mut input = text
        .graphemes(true)
        .flat_map(|cluster| cluster.split_inclusive(hidden))
        .peekable();
    let mut start = true;
    let color = match label {
        "+ " => Color::Green,
        "- " => Color::Red,
        _ => theme::ACCENT,
    };
    std::iter::from_fn(move || {
        input.peek()?;
        let prefix = if start || matches!(label, "+ " | "- " | "> ") {
            label
        } else {
            "  "
        };
        let mut spans = vec![Span::styled(prefix, Style::new().fg(color).bold())];
        let mut used = theme::cell_width(prefix);
        let mut buffer = String::new();
        while let Some(&grapheme) = input.peek() {
            let piece = reveal_hidden(grapheme);
            let cells = unicode_width::UnicodeWidthStr::width(piece.as_ref());
            if used + cells > width && (!buffer.is_empty() || spans.len() > 1) {
                break;
            }
            used += cells;
            match piece {
                Cow::Borrowed(raw) => buffer.push_str(raw),
                Cow::Owned(escape) => {
                    spans.push(Span::raw(std::mem::take(&mut buffer)));
                    spans.push(Span::styled(escape, Style::new().underlined()));
                }
            }
            input.next();
            start = grapheme.ends_with('\n');
            if start {
                break;
            }
        }
        spans.push(Span::raw(buffer));
        Some(Line::from(spans))
    })
}

fn history(frame: &mut Frame, area: Rect, app: &App, selected: usize) {
    let sessions = app.sessions.sessions();
    let hint = if app.delete_armed == Some(selected) {
        "   press d again to delete · ↑↓ to cancel"
    } else {
        "   ↑↓ select · enter open · d delete · esc close"
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled("Conversation history", Style::new().bold()),
            Span::styled(hint, theme::dim()),
        ]),
        Line::from(""),
    ];
    if sessions.is_empty() {
        lines.push(Line::styled("no saved conversations", theme::dim()));
        render_card(frame, area, lines);
        return;
    }
    let max_rows = crate::app::OVERLAY_ROWS;
    let start = selected.saturating_sub(max_rows - 1);
    let end = (start + max_rows).min(sessions.len());
    for (index, session) in sessions[start..end].iter().enumerate() {
        let index = start + index;
        let is_selected = index == selected;
        let marker = if is_selected { "> " } else { "  " };
        let label = format!("{marker}{}", session.title);
        let meta = format!("  · {} msgs", session.messages.len());
        let line = if is_selected {
            Line::from(vec![
                Span::styled(label, Style::new().bold().bg(theme::SELECT_BG)),
                Span::styled(meta, Style::new().bg(theme::SELECT_BG)),
            ])
        } else {
            Line::from(vec![Span::raw(label), Span::styled(meta, theme::dim())])
        };
        lines.push(line);
    }
    render_card(frame, area, lines);
}

fn code(frame: &mut Frame, area: Rect, app: &App, selected: usize) {
    let blocks = app.code_blocks();
    let mut lines = vec![
        Line::from(vec![
            Span::styled("Code blocks", Style::new().bold()),
            Span::styled("   ↑↓ select · enter copy · esc close", theme::dim()),
        ]),
        Line::from(""),
    ];
    if blocks.is_empty() {
        lines.push(Line::styled(
            "no code blocks in this conversation",
            theme::dim(),
        ));
        render_card(frame, area, lines);
        return;
    }
    let max_rows = crate::app::OVERLAY_ROWS;
    let start = selected.saturating_sub(max_rows - 1);
    let end = (start + max_rows).min(blocks.len());
    for (index, block) in blocks[start..end].iter().enumerate() {
        let index = start + index;
        let is_selected = index == selected;
        let marker = if is_selected { "> " } else { "  " };
        let lang = if block.lang.is_empty() {
            "code"
        } else {
            block.lang.as_str()
        };
        let line_count = block.code.lines().count();
        let preview = preview_text(&block.code);
        let label = format!(
            "{marker}{:>2} · {lang} · {line_count} lines · {preview}",
            index + 1
        );
        let line = if is_selected {
            Line::from(Span::styled(
                label,
                Style::new().bold().bg(theme::SELECT_BG),
            ))
        } else {
            Line::from(label)
        };
        lines.push(line);
    }
    render_card(frame, area, lines);
}

fn models(frame: &mut Frame, area: Rect, app: &App, selected: usize) {
    let mut lines = vec![Line::from(vec![
        Span::styled("Models", Style::new().bold()),
        Span::styled(
            "   ↑↓ select · enter switch · r refresh · esc close",
            theme::dim(),
        ),
    ])];
    lines.push(Line::from(""));

    if app.models.ids.is_empty() {
        if app.models.loading {
            lines.push(Line::styled("loading models from the API…", theme::dim()));
        } else if let Some(error) = &app.models.error {
            lines.push(Line::from(Span::styled(
                format!("couldn't load models: {error}"),
                Style::new().fg(Color::Red),
            )));
            lines.push(Line::styled("press r to retry", theme::dim()));
        } else {
            lines.push(Line::styled(
                "no models available — press r to fetch",
                theme::dim(),
            ));
        }
        if !app.models.loading {
            lines.push(Line::styled(
                "esc to close · /model <id> for manual entry",
                theme::dim(),
            ));
        }
        render_card(frame, area, lines);
        return;
    }

    let selected = selected.min(app.models.ids.len() - 1);
    let max_rows = crate::app::OVERLAY_ROWS;
    let start = selected.saturating_sub(max_rows - 1);
    let end = (start + max_rows).min(app.models.ids.len());
    for (offset, id) in app.models.ids[start..end].iter().enumerate() {
        let index = start + offset;
        let is_selected = index == selected;
        let marker = if is_selected { "> " } else { "  " };
        let label = format!("{marker}{id}");
        let meta = if id == &app.config.model {
            "  · active"
        } else {
            ""
        };
        let line = if is_selected {
            Line::from(vec![
                Span::styled(label, Style::new().bold().bg(theme::SELECT_BG)),
                Span::styled(meta, Style::new().bg(theme::SELECT_BG)),
            ])
        } else {
            Line::from(vec![Span::raw(label), Span::styled(meta, theme::dim())])
        };
        lines.push(line);
    }
    if app.models.loading {
        lines.push(Line::styled("refreshing…", theme::dim()));
    } else if let Some(error) = &app.models.error {
        lines.push(Line::from(Span::styled(
            format!("refresh failed: {error}"),
            Style::new().fg(Color::Red),
        )));
    }
    render_card(frame, area, lines);
}

fn providers(frame: &mut Frame, area: Rect, app: &App, selected: usize) {
    let mut lines = vec![Line::from(vec![
        Span::styled("API Providers", Style::new().bold()),
        Span::styled("   ↑↓ select · enter switch · esc close", theme::dim()),
    ])];
    lines.push(Line::from(""));

    let registry = app.config.providers();
    let selected = selected.min(registry.len().saturating_sub(1));
    for (index, provider) in registry.into_iter().enumerate() {
        let is_selected = index == selected;
        let is_active = provider.id == app.config.provider;
        let marker = if is_selected { "> " } else { "  " };
        let has_key = app.config.api_key_for_provider(&provider.id).is_some();
        let key_status = if has_key {
            "key configured"
        } else if provider.kind == crate::api::providers::ProviderKind::Ollama {
            "key optional"
        } else {
            "no key"
        };

        let custom_tag = if provider.is_custom {
            "  · custom"
        } else {
            ""
        };
        let provider = app.config.resolved_profile(provider);
        let endpoint = crate::app::providers::display_endpoint(if is_active {
            &app.config.base_url
        } else {
            &provider.base_url
        });
        let label = format!("{marker}{:<13} · {endpoint}{custom_tag}", provider.name);
        let meta = if is_active {
            format!("  · active ({key_status})")
        } else {
            format!("  · ({key_status})")
        };
        let line = if is_selected {
            Line::from(vec![
                Span::styled(label, Style::new().bold().bg(theme::SELECT_BG)),
                Span::styled(meta, Style::new().bg(theme::SELECT_BG)),
            ])
        } else {
            Line::from(vec![Span::raw(label), Span::styled(meta, theme::dim())])
        };
        lines.push(line);
    }
    lines.push(Line::from(""));
    lines.push(Line::styled(
        "add OpenAI-compatible or Ollama endpoints under \"custom_providers\" in config.json",
        theme::dim(),
    ));
    render_card(frame, area, lines);
}

fn effort(frame: &mut Frame, area: Rect, app: &App, selected: usize) {
    let efforts = crate::app::overlay::reasoning_efforts();
    let mut lines = vec![Line::from(vec![
        Span::styled("Reasoning effort", Style::new().bold()),
        Span::styled("   ↑↓ select · enter apply · esc close", theme::dim()),
    ])];
    lines.push(Line::from(""));

    let selected = selected.min(efforts.len().saturating_sub(1));
    for (index, effort) in efforts.iter().enumerate() {
        let is_selected = index == selected;
        let is_active = *effort == app.config.reasoning_effort;
        let marker = if is_selected { "> " } else { "  " };
        let label = format!("{marker}{:<7}", effort.as_str());
        let meta = if is_active { "  · active" } else { "" };
        let line = if is_selected {
            Line::from(vec![
                Span::styled(label, Style::new().bold().bg(theme::SELECT_BG)),
                Span::styled(meta, Style::new().bg(theme::SELECT_BG)),
            ])
        } else {
            Line::from(vec![Span::raw(label), Span::styled(meta, theme::dim())])
        };
        lines.push(line);
    }
    lines.push(Line::from(""));
    lines.push(Line::styled(
        "auto lets each provider choose its default",
        theme::dim(),
    ));
    render_card(frame, area, lines);
}

fn permissions(frame: &mut Frame, area: Rect, app: &App, selected: usize) {
    let width = usize::from(area.width.saturating_sub(4));
    let hint = if width >= 49 {
        "   ↑↓ select · enter apply · esc close"
    } else {
        "   ↑↓ · enter · esc"
    };
    let header = Line::from(vec![
        Span::styled("Permissions", Style::new().bold()),
        Span::styled(hint, theme::dim()),
    ]);
    let width = width.min(theme::line_width(&header));
    let mut lines = vec![header, Line::from("")];
    for (index, mode) in PermissionMode::ALL.into_iter().enumerate() {
        let (marker, style) = if index == selected {
            ("> ", Style::new().bold().bg(theme::SELECT_BG))
        } else {
            ("  ", Style::new())
        };
        let mut row = vec![Span::styled(format!("{marker}{:<9}", mode.label()), style)];
        if mode == app.sandbox.config.permission_mode {
            row.push(Span::styled("  · active", theme::dim()));
        }
        lines.push(Line::from(row));
    }
    // Reserve the tallest preview so moving the cursor never shifts the list.
    let mut previews = PermissionMode::ALL.map(|mode| {
        theme::wrap_styled(
            vec![Span::styled(mode.description(), theme::dim())],
            width,
            Span::raw(""),
            Span::raw(""),
        )
    });
    let rows = previews.iter().map(Vec::len).max().unwrap_or(0);
    if let Some(preview) = previews.get_mut(selected) {
        lines.push(Line::from(""));
        preview.resize_with(rows, Line::default);
        lines.append(preview);
    }
    render_card(frame, area, lines);
}

/// Maximum preview width in the code list, in terminal cells.
const PREVIEW_WIDTH: usize = 48;

/// First line of a code block, sanitized for single-line display in the code
/// list: tabs become spaces (a raw tab would jump to the terminal's next tab
/// stop and blow past the card edge), other control characters become `�`,
/// and the line is capped at [`PREVIEW_WIDTH`] cells without splitting
/// graphemes. Persian/Arabic text, ZWNJ included, passes through untouched;
/// only layout-breaking characters are replaced.
fn preview_text(code: &str) -> String {
    let line = code.lines().next().unwrap_or("");
    let mut out = String::new();
    let mut used = 0usize;
    for grapheme in line.graphemes(true) {
        let shown = match grapheme {
            "\t" => "  ",
            g if g.chars().all(|ch| !ch.is_control()) => g,
            _ => "�",
        };
        let width = theme::cell_width(shown);
        if used + width > PREVIEW_WIDTH {
            break;
        }
        out.push_str(shown);
        used += width;
    }
    out
}

/// Center a dim rounded card around `lines` and render it.
fn render_card(frame: &mut Frame, area: Rect, lines: Vec<Line<'static>>) {
    let bordered = theme::with_border(lines);
    let width = bordered
        .iter()
        .map(theme::line_width)
        .max()
        .unwrap_or(0)
        .min(area.width as usize);
    let height = bordered.len().min(area.height as usize);
    if width == 0 || height == 0 {
        return;
    }
    let x = area.x + (area.width.saturating_sub(width as u16)) / 2;
    let y = area.y + (area.height.saturating_sub(height as u16)) / 2;
    let rect = Rect {
        x,
        y,
        width: width as u16,
        height: height as u16,
    };
    // Erase the card's rows across the full screen width first. Without this,
    // content drawn behind the popup (shaded code blocks in the transcript are
    // the worst offender) bleeds into the card and the two layers fight each
    // other. Clearing whole rows instead of just the card rect also keeps
    // bidirectional text away from the card: if RTL transcript text stayed on
    // the same rows, a bidi-capable terminal would reorder the card along with
    // the background and the two would visibly interfere.
    let scrim = Rect {
        x: area.x,
        y: rect.y,
        width: area.width,
        height: rect.height,
    };
    frame.render_widget(Clear, scrim);
    frame.render_widget(Paragraph::new(bordered), rect);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Cell;
    use crate::config::Config;
    use crate::session::manager::SessionManager;
    use ratatui::backend::TestBackend;

    #[test]
    fn standard_terminal_help_keeps_the_approval_keys_and_sandbox_commands_visible() {
        for height in [24, 42] {
            let mut terminal = Terminal::new(TestBackend::new(80, height)).unwrap();
            terminal
                .draw(|frame| shortcuts(frame, frame.area()))
                .unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            for part in [
                "y once",
                "n deny",
                "f allow edits to this file for this chat",
                "Tab page",
                "/sandbox",
                "/permissions",
                "read-only | ask | auto",
                "/network",
                "ask | off",
                "/web",
                "/quit",
            ] {
                assert!(text.contains(part), "missing {part} at height {height}");
            }
        }
    }

    #[test]
    fn models_card_renders_in_every_state() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.config.model = "b/2".into();
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        // loading
        app.overlay = Some(Overlay::Models { selected: 0 });
        app.models.loading = true;
        terminal
            .draw(|frame| crate::ui::render(frame, &app, &mut Default::default()))
            .unwrap();

        // loaded, with the active model marked
        app.models.loading = false;
        app.models.ids = vec!["a/1".into(), "b/2".into()];
        app.overlay = Some(Overlay::Models { selected: 1 });
        terminal
            .draw(|frame| crate::ui::render(frame, &app, &mut Default::default()))
            .unwrap();

        // error state
        app.models.ids.clear();
        app.models.error = Some("HTTP 401".into());
        app.overlay = Some(Overlay::Models { selected: 0 });
        terminal
            .draw(|frame| crate::ui::render(frame, &app, &mut Default::default()))
            .unwrap();

        // providers overlay
        app.overlay = Some(Overlay::Providers { selected: 0 });
        terminal
            .draw(|frame| crate::ui::render(frame, &app, &mut Default::default()))
            .unwrap();
        app.overlay = Some(Overlay::Providers { selected: 1 });
        terminal
            .draw(|frame| crate::ui::render(frame, &app, &mut Default::default()))
            .unwrap();

        // reasoning effort overlay
        app.overlay = Some(Overlay::Effort { selected: 2 });
        terminal
            .draw(|frame| crate::ui::render(frame, &app, &mut Default::default()))
            .unwrap();
    }

    #[test]
    fn provider_picker_shows_resolved_endpoints_without_query_credentials() {
        let mut config: Config = serde_json::from_str(
            r#"{
            "provider":"private-gateway",
            "base_url":"https://api.example.test/proxy/v1?token=secret",
            "custom_providers":[{
                "id":"private-gateway",
                "base_url":"https://api.example.test/proxy/v1?token=secret"
            }]
        }"#,
        )
        .unwrap();
        let mut initial = config.find_provider("openai").unwrap();
        initial.base_url = "https://startup.example.test/path/v1?token=secret".into();
        config.initial_provider = Some(initial);
        let mut app = App::new(config, SessionManager::for_tests());
        app.overlay = Some(Overlay::Providers { selected: 3 });
        let mut terminal = Terminal::new(TestBackend::new(120, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &app, &mut Default::default()))
            .unwrap();

        let screen = (0..24)
            .map(|y| {
                (0..120)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(screen.contains("api.example.test/proxy/v1"), "{screen}");
        assert!(screen.contains("startup.example.test/path/v1"), "{screen}");
        assert!(!screen.contains("token"), "{screen}");
        assert!(!screen.contains("secret"), "{screen}");
    }

    #[test]
    fn permissions_card_keeps_the_active_mode_and_layout_while_previewing() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.composer = "/permissions".into();
        app.submit();
        for (width, height) in [(80, 24), (36, 12)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            let mut title = None;
            for (selection, detail) in [
                ("> Ask First", "Review"),
                ("> Auto", "offline"),
                ("> Read Only", "Read and list"),
            ] {
                terminal
                    .draw(|frame| crate::ui::render(frame, &app, &mut Default::default()))
                    .unwrap();
                let screen: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                for part in [
                    "Ask First  · active",
                    "Read Only",
                    "Auto",
                    "enter",
                    "esc",
                    selection,
                    detail,
                ] {
                    assert!(
                        screen.contains(part),
                        "missing {part} at width {width}: {screen}"
                    );
                }
                let position = screen.split_once("Permissions").unwrap().0.chars().count();
                assert_eq!(
                    *title.get_or_insert(position),
                    position,
                    "picker moved at width {width}"
                );
                app.move_permission_selection(1);
            }
        }
    }

    #[test]
    fn effort_card_shows_all_choices_and_the_active_level() {
        let config = Config {
            reasoning_effort: crate::api::types::ReasoningEffort::High,
            ..Default::default()
        };
        let mut app = App::new(config, SessionManager::for_tests());
        app.overlay = Some(Overlay::Effort { selected: 4 });
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &app, &mut Default::default()))
            .unwrap();

        let screen = (0..24)
            .map(|y| {
                (0..80)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        for level in ["auto", "off", "low", "medium", "high", "xhigh", "max"] {
            assert!(screen.contains(level), "{level} missing from:\n{screen}");
        }
        assert!(screen.contains("· active"), "{screen}");
    }

    #[test]
    fn a_resize_notice_cannot_authorize_a_call() {
        let review = Review::Shell {
            command: "echo ok".into(),
            cwd: "/tmp/test".into(),
            reason: None,
            full_access: false,
        };
        for (width, height) in [(15, 8), (35, 2), (16, 3)] {
            let area = Rect::new(0, 0, width, height);
            let screen = shown(&review, width, height, 0);
            assert_eq!(review_fits(area), screen.contains("Run offline?"));
            assert_ne!(review_fits(area), screen.contains("Resize"));
        }
    }

    fn shown(review: &Review, width: u16, height: u16, page: usize) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| approval(frame, frame.area(), review, page))
            .unwrap();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| terminal.backend().buffer()[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn approval_shows_the_actual_diff_and_scopes_file_grants_to_edits() {
        for (edit, title) in [(true, "Edit this file?"), (false, "Replace this file?")] {
            let review = Review::File {
                path: "src/main.rs".into(),
                before: Some("unchanged\nlet x = 1;\r\nsame\n".into()),
                after: "unchanged\nlet x = 2;\nsame\n".into(),
                edit,
            };
            let text = shown(&review, 80, 24, 0);
            for part in [
                title,
                "src/main.rs",
                "line 2",
                r"- let x = 1;\r\n",
                r"+ let x = 2;\n",
            ] {
                assert!(text.contains(part), "{part} missing from {text}");
            }
            assert!(!text.contains("unchanged"));
            assert_eq!(
                text.contains("[f] Allow edits to this file for this chat"),
                edit
            );
            for key in ["[y] Allow once", "[n] Deny", "[Esc] Interrupt"] {
                assert!(text.contains(key), "{text}");
            }
        }
        let create = Review::File {
            path: "src/new\u{202e}.rs".into(),
            before: None,
            after: "a\nb".into(),
            edit: false,
        };
        let text = shown(&create, 80, 24, 0);
        assert!(
            text.contains("Create this file?") && text.contains(r"src/new\u{202E}.rs"),
            "{text}"
        );
        assert!(text.contains(r"+ a\n") && text.contains("+ b") && !text.contains(r"+ b\n"));
        assert!(!text.contains("[f]"));
    }

    #[test]
    fn approval_diff_preserves_newlines_and_empty_changes() {
        for (old, new, expected) in [
            ("a", "a\n", r"+ a\n"),
            ("a\n", "a", r"- a\n"),
            ("a\nb\n", "a\n\nb\n", r"+ \n"),
            ("a\nb\n", "b\n", r"- a\n"),
            ("x", "x", "No content changes"),
        ] {
            let review = Review::File {
                path: "a.rs".into(),
                before: Some(old.into()),
                after: new.into(),
                edit: false,
            };
            let text = shown(&review, 80, 24, 0);
            assert!(text.contains(expected), "{expected} missing from {text}");
        }
    }

    #[test]
    fn shell_card_keeps_the_command_directory_and_actual_scope_distinct() {
        for (network, full_access, title) in [
            (false, false, "Run this command offline?"),
            (true, false, "Allow network access for this command?"),
            (true, true, "Full Access for one command?"),
        ] {
            let review = Review::Shell {
                command: "echo  hello\n  echo\tthere".into(),
                cwd: "/tmp/work dir".into(),
                reason: network.then(|| "fetch\x1b[2J docs".into()),
                full_access,
            };
            let text = shown(&review, 90, 24, 0);
            for part in [
                title,
                "/tmp/work dir",
                r"$ echo  hello\n",
                r"$   echo\tthere",
                "child processes",
            ] {
                assert!(text.contains(part), "{part} missing from {text}");
            }
            assert_eq!(text.contains("any host"), network, "{text}");
            assert_eq!(text.contains("untrusted"), network);
            assert_eq!(text.contains(r"fetch\u{1B}[2J docs"), network);
            assert_eq!(text.contains("your files"), full_access);
            assert_eq!(text.contains("workspace files"), !full_access);
            assert!(!text.contains("[f]") && !text.contains('\x1b'));
        }
    }

    #[test]
    fn a_long_model_reason_cannot_push_a_short_command_off_the_first_page() {
        let review = Review::Shell {
            command: "ls".into(),
            cwd: "/project".into(),
            reason: Some("x".repeat(240)),
            full_access: false,
        };
        let first = shown(&review, 60, 10, 0);
        assert!(
            first.contains("$ ls") && first.contains("any host"),
            "{first}"
        );
        let next = shown(&review, 60, 10, 1);
        assert!(
            next.contains("untrusted") && next.contains("> xxxxx"),
            "{next}"
        );
    }

    #[test]
    fn full_access_warning_stays_prominent_on_a_bordered_card() {
        let review = Review::Shell {
            command: "ls".into(),
            cwd: "/project".into(),
            reason: Some("model text".into()),
            full_access: true,
        };
        let mut terminal = Terminal::new(TestBackend::new(90, 20)).unwrap();
        terminal
            .draw(|frame| approval(frame, frame.area(), &review, 0))
            .unwrap();
        let heading = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .find(|cell| cell.symbol() == "F")
            .unwrap();
        assert!(heading.modifier.contains(Modifier::BOLD));
        assert_eq!(heading.fg, theme::ERROR_COLOR);
    }

    #[test]
    fn web_approval_discloses_the_recipient_and_pages_the_entire_argument() {
        for (recipient, argument, search) in [
            (
                "docs.rs",
                format!("https://docs.rs/{}?last", "a".repeat(80)),
                false,
            ),
            ("www.bing.com", format!("{}last", "漢".repeat(40)), true),
        ] {
            let review = Review::Web {
                recipient: recipient.into(),
                argument,
                search,
            };
            let first = shown(&review, 32, 6, 0);
            let second = shown(&review, 32, 6, 1);
            assert!(
                first.contains(recipient) && first.contains("Tab"),
                "{first}"
            );
            assert!(second.contains("last"), "{second}");
            assert!(!first.contains("[f]"));
            assert_eq!(first, shown(&review, 32, 6, 2));
        }
    }

    #[test]
    fn large_commands_and_diffs_are_pageable_on_small_screens() {
        let command = Review::Shell {
            command: format!("{}END", "x".repeat(256)),
            cwd: "/tmp/project".into(),
            reason: None,
            full_access: false,
        };
        let edit = Review::File {
            path: "a.txt".into(),
            before: Some("before".into()),
            after: format!("{}END", "x".repeat(256)),
            edit: true,
        };
        for review in [&command, &edit] {
            let first = shown(review, 30, 8, 0);
            assert!(first.contains("Tab") && first.contains("Esc"), "{first}");
            assert!(first.contains("page 1"), "{first}");
            assert!(first.contains("once") && first.contains("deny"), "{first}");
            assert!((1..8).any(|n| shown(review, 30, 8, n).contains("END")));
            for (width, height) in [(1, 1), (10, 3), (20, 4), (40, 8), (200, 60)] {
                shown(review, width, height, usize::MAX);
            }
        }
        assert!(shown(&command, 30, 8, 0).contains("processes"));
        let next = shown(&edit, 30, 8, 1);
        assert!(
            next.contains("+ xxxxx"),
            "a continuation must keep its diff sign: {next}"
        );
        let large = Review::File {
            path: "large.txt".into(),
            before: None,
            after: "x".repeat(4 * 1024 * 1024),
            edit: false,
        };
        assert!(shown(&large, 60, 10, 0).contains("Tab"));
    }

    #[test]
    fn approval_reveals_characters_that_hide_or_reorder_text() {
        assert_eq!(reveal_hidden("echo\u{202E}cte"), r"echo\u{202E}cte");
        assert_eq!(reveal_hidden("a\u{200B}b\u{E0041}"), r"a\u{200B}b\u{E0041}");
        assert_eq!(reveal_hidden("a\tb"), r"a\tb");
        assert_eq!(reveal_hidden("x\x1b[2J\r\u{061c}"), r"x\u{1B}[2J\r\u{61C}");
        assert_eq!(reveal_hidden("می‌شود ls -la"), "می‌شود ls -la");
    }

    #[test]
    fn every_control_is_visible_even_in_a_single_wide_grapheme() {
        let text = format!("漢{}END", "\u{E0041}".repeat(20));
        let rows: Vec<_> = review_rows("$ ", &text, 20).collect();
        assert!(rows.iter().all(|line| theme::line_width(line) <= 20));
        let shown: String = rows.iter().map(Line::to_string).collect();
        assert_eq!(shown.matches(r"\u{E0041}").count(), 20);
        assert!(shown.ends_with("END"));
    }

    #[test]
    fn even_a_three_row_card_lists_the_keys_for_paging() {
        let review = Review::File {
            path: "test.txt".into(),
            before: Some("hello".into()),
            after: "new".into(),
            edit: true,
        };
        let text = shown(&review, 32, 3, 0);
        assert!(text.contains("Tab") && text.contains("Esc"), "{text}");
    }

    #[test]
    fn preview_sanitizes_layout_breaking_characters() {
        assert_eq!(preview_text("\tindented"), "  indented");
        assert_eq!(preview_text("ok\x07no"), "ok�no");
        // Persian passes through untouched, including ZWNJ.
        assert_eq!(preview_text("می‌شود سلام"), "می‌شود سلام");
        assert_eq!(preview_text(""), "");
        // Capped by cells, not chars.
        assert!(theme::cell_width(&preview_text(&"x".repeat(100))) <= PREVIEW_WIDTH);
        assert_eq!(preview_text(&"x".repeat(100)).len(), PREVIEW_WIDTH);
    }

    #[test]
    fn code_card_stays_aligned_with_persian_content() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.cells.push(Cell::Assistant(
            concat!(
                "این یک پاسخ فارسی است\n",
                "```python\n",
                "print(\"سلام دنیا\")\n",
                "# توضیح فارسی\n",
                "```\n",
                "متن پایانی",
            )
            .into(),
        ));
        app.open_code();
        assert!(matches!(
            app.overlay,
            Some(crate::app::Overlay::Code { .. })
        ));

        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, &app, &mut Default::default()))
            .unwrap();
        let buffer = terminal.backend().buffer();

        // The overlay card is the only centered (x > 0) bordered box: the
        // transcript's own boxes hug the left edge.
        let mut top = None;
        for y in 0..24u16 {
            for x in 0..80u16 {
                if buffer[(x, y)].symbol() == "╭" && x > 0 {
                    top = Some((x, y));
                }
            }
        }
        let (x0, y0) = top.expect("code card top border should be visible");
        let x1 = (x0..80)
            .find(|x| buffer[(*x, y0)].symbol() == "╮")
            .expect("code card top border should close");
        let y1 = (y0 + 1..24)
            .find(|y| buffer[(x0, *y)].symbol() == "╰")
            .expect("code card bottom border should be visible");
        assert_eq!(buffer[(x1, y1)].symbol(), "╯");

        // Every card row spans exactly the same columns with intact side
        // borders, and no background text leaks onto the card's rows (the
        // scrim keeps bidi-capable terminals from reordering the card with
        // the Persian transcript behind it).
        for y in y0 + 1..y1 {
            assert_eq!(buffer[(x0, y)].symbol(), "│", "left border at row {y}");
            assert_eq!(buffer[(x1, y)].symbol(), "│", "right border at row {y}");
            for x in 0..x0 {
                assert_eq!(buffer[(x, y)].symbol(), " ", "scrim gap at ({x}, {y})");
            }
            for x in x1 + 1..80 {
                assert_eq!(buffer[(x, y)].symbol(), " ", "scrim gap at ({x}, {y})");
            }
        }
    }
}
