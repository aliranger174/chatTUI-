//! Reasoning ("thinking") display: a shimmering `✻ Thinking…` header while
//! the model's reasoning streams in, collapsing into a quiet
//! `✻ Thought for 12 seconds` / `✻ Thought for 1 hour 15 minutes` card once
//! the answer starts. The reasoning itself
//! arrives separately from the answer (see `StreamEvent::Reasoning`).

use crate::ui::{selection::Row, theme};
use ratatui::prelude::*;

/// Sweep a bright highlight along `text`, one character per tick.
pub fn shimmer(text: &str, tick: u64, base: Style) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    let span = chars.len() as u64 + 8;
    let head = tick % span;
    chars
        .into_iter()
        .enumerate()
        .map(|(index, ch)| {
            let distance = (index as i64 - head as i64).unsigned_abs();
            let style = match distance {
                0 => base.fg(Color::White).bold(),
                1 => base.fg(theme::ACCENT).bold(),
                2 => base.fg(theme::ACCENT),
                _ => base.fg(theme::DIM),
            };
            Span::styled(ch.to_string(), style)
        })
        .collect()
}

/// The animated glyph used by the thinking header.
pub fn glyph(tick_ms: u64) -> &'static str {
    theme::SPINNER[(tick_ms / 120) as usize % theme::SPINNER.len()]
}

/// Render a reasoning segment for the transcript.
///
/// * `open`      – still streaming, so animate and always show the tail.
/// * `expanded`  – the user asked to keep finished reasoning visible (`ctrl+r`).
/// * `secs`      – how long the finished reasoning took, when it was measured.
/// * `tick_ms`   – animation clock (elapsed stream time).
pub(super) fn render_segment(
    text: &str,
    width: usize,
    open: bool,
    expanded: bool,
    secs: Option<u64>,
    tick_ms: u64,
) -> Vec<Row> {
    let mut lines: Vec<Row> = Vec::new();
    let bar = Span::styled("┃ ", Style::new().fg(theme::DIM));

    if open {
        let mut header = vec![Span::styled(
            format!("{} ", glyph(tick_ms)),
            Style::new().fg(theme::ACCENT).bold(),
        )];
        header.extend(shimmer("Thinking", tick_ms / 90, Style::new().italic()));
        header.push(Span::styled(
            format!("  {}", theme::fmt_elapsed(tick_ms / 1000)),
            theme::dim(),
        ));
        lines.push(Line::from(header).into());
    } else {
        let arrow = if expanded { "▾" } else { "▸" };
        lines.push(
            Line::from(vec![
                Span::styled("✻ ", Style::new().fg(theme::ACCENT)),
                Span::styled(
                    format!("Thought{}", summary(secs)),
                    Style::new().fg(theme::DIM).italic(),
                ),
                Span::styled(format!("  {arrow} ctrl+r"), theme::dim()),
            ])
            .into(),
        );
    }

    if !open && !expanded {
        return lines;
    }

    // Body: dim italic prose behind a left rule. While streaming we only keep
    // the tail so the reasoning never pushes the answer off screen.
    let body: Vec<&str> = text.lines().map(str::trim_end).collect();
    let shown: Vec<&str> = if open && body.len() > 6 {
        body[body.len() - 6..].to_vec()
    } else {
        body
    };
    let style = Style::new().fg(theme::DIM).italic();
    for raw in shown {
        if raw.trim().is_empty() {
            continue;
        }
        lines.extend(Row::wrapped(
            theme::wrap_styled(
                vec![Span::styled(theme::clamp_text(raw, 2000), style)],
                width.saturating_sub(2).max(8),
                bar.clone(),
                bar.clone(),
            ),
            false,
        ));
    }
    lines
}

/// ` for 12 seconds`, ` for 2 minutes 5 seconds` or ` for 1 hour 15
/// minutes`: the non-zero hours, minutes and seconds, at least one second.
/// Empty when the time was not measured (chats saved before reasoning was
/// timed).
fn summary(secs: Option<u64>) -> String {
    let Some(secs) = secs else {
        return String::new();
    };
    let secs = secs.max(1);
    let parts: Vec<String> = [(secs / 3600, "hour"), (secs / 60 % 60, "minute"), (secs % 60, "second")]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, name)| {
            if count == 1 {
                format!("1 {name}")
            } else {
                format!("{count} {name}s")
            }
        })
        .collect();
    format!(" for {}", parts.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapsed_segment_is_one_line() {
        let lines = render_segment("some long reasoning", 60, false, false, Some(3), 0);
        assert_eq!(lines.len(), 1);
        assert!(render_segment("some long reasoning", 60, false, true, Some(3), 0).len() > 1);
    }

    #[test]
    fn the_summary_shows_how_long_the_model_thought() {
        assert_eq!(summary(Some(12)), " for 12 seconds");
        assert_eq!(summary(Some(1)), " for 1 second");
        assert_eq!(summary(Some(0)), " for 1 second");
        assert_eq!(summary(Some(60)), " for 1 minute");
        assert_eq!(summary(Some(61)), " for 1 minute 1 second");
        assert_eq!(summary(Some(125)), " for 2 minutes 5 seconds");
        assert_eq!(summary(Some(600)), " for 10 minutes");
        assert_eq!(summary(Some(3600)), " for 1 hour");
        assert_eq!(summary(Some(4500)), " for 1 hour 15 minutes");
        assert_eq!(summary(Some(7322)), " for 2 hours 2 minutes 2 seconds");
        assert_eq!(summary(None), "");
    }
}
