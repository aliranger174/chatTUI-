//! Root layout: a scrollback transcript filling the screen, with a borderless
//! bottom pane beneath it holding the slash-command popup, the optional
//! `Working` row, the `› ` composer, and a hint/context footer.

pub mod composer;
pub mod markdown;
pub mod overlay;
pub mod selection;
pub mod status;
pub mod theme;
pub mod thinking;
pub mod transcript;

use crate::app::App;
use ratatui::prelude::*;
use ratatui::widgets::Paragraph;
use std::sync::OnceLock;

/// <https://no-color.org>: a non-empty `NO_COLOR` turns colours off.
fn no_color() -> bool {
    static NO_COLOR: OnceLock<bool> = OnceLock::new();
    *NO_COLOR.get_or_init(|| std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()))
}

/// Drop every colour from a drawn frame, keeping bold, dim and the like.
fn strip_colors(buffer: &mut Buffer) {
    for cell in &mut buffer.content {
        cell.set_fg(Color::Reset).set_bg(Color::Reset);
    }
}

pub fn render(frame: &mut Frame, app: &App, selection: &mut selection::Selection) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = area.width;

    let popup_h = if app.slash_open() {
        composer::slash_popup_lines(app, width as usize).len() as u16
    } else {
        0
    };
    let working_h = u16::from(app.streaming);
    let prompt_h = composer::row_count(app, width).max(1);
    // [popup][working][gap][prompt][gap][footer]
    let bottom_h = (popup_h + working_h + 1 + prompt_h + 1 + 1).min(area.height.saturating_sub(1));

    let [transcript_area, bottom] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(bottom_h)]).areas(area);

    if app.overlay.is_some() || app.awaiting_approval() {
        selection.cancel();
    }
    let mut workspace_visible = false;
    selection.render(frame, transcript_area, || {
        let (rows, visible) = transcript::visible(transcript_area, app);
        workspace_visible = visible;
        rows
    });

    let mut y = bottom.y;
    let row = |y: u16, height: u16| -> Rect {
        Rect {
            x: bottom.x,
            y,
            width: bottom.width,
            height,
        }
    };

    if popup_h > 0 {
        let lines = composer::slash_popup_lines(app, width as usize);
        frame.render_widget(
            Paragraph::new(lines),
            row(y, popup_h.min(bottom.bottom() - y)),
        );
        y += popup_h;
    }
    if working_h > 0 && y < bottom.bottom() {
        status::render(frame, row(y, 1), app);
        y += 1;
    }
    y = (y + 1).min(bottom.bottom()); // gap
    if y < bottom.bottom() {
        let prompt_area = row(y, prompt_h.min(bottom.bottom() - y));
        if let Some(cursor) = composer::render_prompt(frame, prompt_area, app) {
            frame.set_cursor_position(cursor);
        }
        y += prompt_area.height;
    }
    // Use the existing gap above the footer when the header has scrolled away.
    if !workspace_visible && y < bottom.bottom() {
        status::render_workspace(frame, row(y, 1), app);
    }
    y = (y + 1).min(bottom.bottom());
    if y < bottom.bottom() {
        composer::render_footer(frame, row(y, 1), app);
    }

    if let Some(overlay) = app.overlay {
        overlay::render(frame, area, app, overlay);
    } else if let Some(pending) = app.approval_request() {
        overlay::approval(frame, area, &pending.review, app.approval_page());
    }
    if no_color() {
        strip_colors(frame.buffer_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::session::manager::SessionManager;
    use ratatui::backend::TestBackend;

    #[test]
    fn strip_colors_removes_colours_but_keeps_text_and_bold() {
        let mut buffer = Buffer::empty(Rect::new(0, 0, 4, 1));
        buffer.set_string(0, 0, "hi", Style::new().fg(Color::Cyan).bg(Color::DarkGray).bold());
        strip_colors(&mut buffer);
        let cell = &buffer[(0, 0)];
        assert_eq!(cell.symbol(), "h");
        assert_eq!((cell.fg, cell.bg), (Color::Reset, Color::Reset));
        assert!(cell.modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn renders_full_ui_without_panicking() {
        let app = App::new(Config::default(), SessionManager::for_tests());
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| render(frame, &app, &mut Default::default()))
            .expect("root render should succeed");
    }

    #[test]
    fn interrupted_reasoning_collapses_and_can_be_expanded() {
        for expanded in [false, true] {
            let mut app = App::new(Config::default(), SessionManager::for_tests());
            app.streaming = true;
            app.reasoning = "saved reasoning".into();
            app.show_thinking = expanded;
            app.escape();
            app.rebuild_cells();
            assert_eq!(app.show_thinking, expanded);

            let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
            for _ in 0..2 {
                terminal.draw(|frame| render(frame, &app, &mut Default::default())).unwrap();
                let screen: String = terminal
                    .backend()
                    .buffer()
                    .content
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(screen.contains("✻ Thought"), "{screen}");
                assert!(!screen.contains("Thinking"), "{screen}");
                assert!(!screen.contains("esc to interrupt"), "{screen}");
                assert_eq!(
                    screen.contains("saved reasoning"),
                    app.show_thinking,
                    "{screen}"
                );
                app.toggle_thinking();
            }
        }
    }

    #[test]
    fn renders_ui_in_every_state() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();

        // slash popup open
        app.composer = "/he".into();
        terminal.draw(|frame| render(frame, &app, &mut Default::default())).unwrap();

        // streaming state
        app.composer.clear();
        app.streaming = true;
        app.response = "streaming **response**".into();
        terminal.draw(|frame| render(frame, &app, &mut Default::default())).unwrap();

        // streaming reasoning and a finished, collapsed block
        app.response.clear();
        app.reasoning = "weighing the options".into();
        terminal.draw(|frame| render(frame, &app, &mut Default::default())).unwrap();
        app.streaming = false;
        app.reasoning.clear();
        app.cells.push(crate::app::Cell::Reasoning("because of X".into(), Some(4)));
        app.cells.push(crate::app::Cell::Assistant("Here is the answer.".into()));
        terminal.draw(|frame| render(frame, &app, &mut Default::default())).unwrap();
        app.show_thinking = true;
        terminal.draw(|frame| render(frame, &app, &mut Default::default())).unwrap();
        app.show_thinking = false;

        // overlays
        app.overlay = Some(crate::app::Overlay::Shortcuts);
        terminal.draw(|frame| render(frame, &app, &mut Default::default())).unwrap();
        let shortcuts: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(shortcuts.contains("ctrl+backspace") && shortcuts.contains("ctrl+g"));
        assert!(shortcuts.contains("ctrl+o"));
        assert!(!shortcuts.contains("ctrl+t"));
        app.open_history();
        terminal.draw(|frame| render(frame, &app, &mut Default::default())).unwrap();

        // code overlay
        app.cells.push(crate::app::Cell::Assistant(
            "```rust\nlet x = 1;\n```".into(),
        ));
        app.open_code();
        terminal.draw(|frame| render(frame, &app, &mut Default::default())).unwrap();

        // models overlay (loading + loaded)
        app.overlay = Some(crate::app::Overlay::Models { selected: 0 });
        app.models.loading = true;
        terminal.draw(|frame| render(frame, &app, &mut Default::default())).unwrap();
        app.models.loading = false;
        app.models.ids = vec!["AcmeAI/acme-model-1".into()];
        terminal.draw(|frame| render(frame, &app, &mut Default::default())).unwrap();
        app.models.ids.clear();

        // providers overlay
        app.overlay = Some(crate::app::Overlay::Providers { selected: 0 });
        terminal.draw(|frame| render(frame, &app, &mut Default::default())).unwrap();

        // tiny terminal
        app.overlay = None;
        let mut tiny = Terminal::new(TestBackend::new(20, 6)).unwrap();
        tiny.draw(|frame| render(frame, &app, &mut Default::default())).unwrap();
    }
}
