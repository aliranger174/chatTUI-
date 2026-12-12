//! The `• Working (12s • esc to interrupt)` row drawn above the composer
//! while a response is streaming — plus the shimmering `Retrying` countdown
//! shown while the client waits out a same-model retry backoff, and the
//! `Waiting for your approval` row while a tool call needs a `y` / `n`.

use crate::app::{App, RetryView};
use crate::ui::theme::{self, SPINNER};
use crate::ui::thinking;
use ratatui::prelude::*;
use ratatui::widgets::Paragraph;

pub fn render(frame: &mut Frame, area: Rect, app: &App) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if app.context_preparing {
        frame.render_widget(Paragraph::new("Preparing context… esc to interrupt"), area);
        return;
    }
    if app.awaiting_approval() {
        render_approval(frame, area, app);
        return;
    }
    if app.is_stopping_tool() {
        frame.render_widget(Paragraph::new("Stopping current tool… waiting for its outcome"), area);
        return;
    }
    if let Some(retry) = &app.retry_state {
        render_retry(frame, area, app, retry);
        return;
    }
    if app.is_thinking() {
        render_thinking(frame, area, app);
        return;
    }
    let glyph = SPINNER[(app.elapsed_ms() / 120) as usize % SPINNER.len()];

    let working_text = if app.agent_mode && app.config.sandbox.enabled {
        "Working (agent)".to_string()
    } else {
        "Working".to_string()
    };

    let line = Line::from(vec![
        Span::styled(glyph, Style::new().fg(theme::ACCENT).bold()),
        Span::raw(" "),
        Span::styled(working_text, Style::new().bold()),
        Span::raw(" "),
        Span::styled(
            format!("({} • ", theme::fmt_elapsed(app.elapsed_secs())),
            theme::dim(),
        ),
        Span::raw("esc"),
        Span::styled(" to interrupt)", theme::dim()),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

/// The `✻ Waiting for your approval (y approve • n deny • esc to interrupt)`
/// row: the agent is paused on a tool call until the user answers (`/approve`).
fn render_approval(frame: &mut Frame, area: Rect, app: &App) {
    let glyph = SPINNER[(app.elapsed_ms() / 120) as usize % SPINNER.len()];
    let line = Line::from(vec![
        Span::styled(glyph, Style::new().fg(Color::Yellow).bold()),
        Span::raw(" "),
        Span::styled("Waiting for your approval", Style::new().bold()),
        Span::styled(" (", theme::dim()),
        Span::raw("y"),
        Span::styled(" approve • ", theme::dim()),
        Span::raw("n"),
        Span::styled(" deny • ", theme::dim()),
        Span::raw("esc"),
        Span::styled(" to interrupt)", theme::dim()),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

/// The `✻ Thinking… (12s • esc to interrupt)` row, with a shimmering label.
/// The reasoning itself is not echoed here; it lives in the transcript.
fn render_thinking(frame: &mut Frame, area: Rect, app: &App) {
    let tick = app.elapsed_ms();
    let mut spans = vec![Span::styled(
        format!("{} ", thinking::glyph(tick)),
        Style::new().fg(theme::ACCENT).bold(),
    )];
    spans.extend(thinking::shimmer(
        "Thinking",
        tick / 90,
        Style::new().italic(),
    ));
    spans.push(Span::styled(
        format!(" ({} • ", theme::fmt_elapsed(app.elapsed_secs())),
        theme::dim(),
    ));
    spans.push(Span::raw("esc"));
    spans.push(Span::styled(" to interrupt)", theme::dim()));
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The `↻ Retrying in 1.8s (attempt 2/3 · reason • esc to interrupt)` row.
/// Same shimmer treatment as the thinking indicator; the countdown is
/// derived from the retry state on every redraw, so the ~20fps render loop
/// animates it for free. When the retry succeeds the state is cleared and
/// this row simply disappears.
fn render_retry(frame: &mut Frame, area: Rect, app: &App, retry: &RetryView) {
    let tick = app.elapsed_ms();
    let remaining = retry.wait.saturating_sub(retry.started.elapsed());
    let mut spans = vec![Span::styled(
        format!("{} ", thinking::glyph(tick)),
        Style::new().fg(Color::Yellow).bold(),
    )];
    spans.extend(thinking::shimmer(
        "Retrying",
        tick / 90,
        Style::new().italic(),
    ));
    spans.push(Span::styled(
        format!(" in {:.1}s ", remaining.as_secs_f64()),
        Style::new().bold(),
    ));
    spans.push(Span::styled(
        format!("(attempt {}/{} · ", retry.attempt, retry.max),
        theme::dim(),
    ));
    let used = theme::spans_width(&spans);
    let tail = " • esc to interrupt)";
    let room = (area.width as usize).saturating_sub(used + theme::cell_width(tail) + 2);
    if room > 8 {
        spans.push(Span::styled(
            theme::clamp_text(&retry.reason, room),
            theme::dim(),
        ));
    }
    spans.push(Span::styled(" • ", theme::dim()));
    spans.push(Span::raw("esc"));
    spans.push(Span::styled(" to interrupt)", theme::dim()));
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::session::manager::SessionManager;
    use ratatui::backend::TestBackend;

    #[test]
    fn the_thinking_row_ends_at_esc_to_interrupt() {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.streaming = true;
        app.reasoning = "first idea\nweighing the second option".into();
        assert!(app.is_thinking());
        let mut terminal = ratatui::Terminal::new(TestBackend::new(120, 1)).unwrap();
        terminal.draw(|frame| render(frame, frame.area(), &app)).unwrap();
        let row: String = terminal.backend().buffer().content.iter().map(|c| c.symbol()).collect();
        assert!(row.contains("esc to interrupt)"), "{row}");
        assert!(!row.contains("weighing"), "{row}");
        assert_eq!(row.trim_end().split("to interrupt)").nth(1), Some(""), "{row}");
    }
}
