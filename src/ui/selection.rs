//! Selection belongs to the last drawn viewport. During a drag the app can
//! keep receiving events without moving the text under the pointer.
use ratatui::prelude::*;
use ratatui::text::StyledGrapheme;
use std::ops::Range;
use unicode_width::UnicodeWidthStr;

/// Keep the range of text spans separate from decorative prefixes and borders.
/// A continuation has no newline before it when copied.
pub(super) struct Row {
    pub line: Line<'static>,
    content: Option<Range<usize>>,
    continued: bool,
    /// Cell index of the work row this line belongs to, for clicks.
    pub work: Option<usize>,
}

impl From<Line<'static>> for Row {
    fn from(line: Line<'static>) -> Self {
        Self {
            content: Some(0..line.spans.len()),
            line,
            continued: false,
            work: None,
        }
    }
}

impl Row {
    pub fn decoration(line: Line<'static>) -> Self {
        Self {
            line,
            content: None,
            continued: false,
            work: None,
        }
    }

    pub fn inset(line: Line<'static>, left: usize, right: usize, continued: bool) -> Self {
        Self {
            content: Some(left..line.spans.len() - right),
            line,
            continued,
            work: None,
        }
    }

    /// Shift the row right by two columns. The indent is not copied.
    pub fn indented(mut self) -> Self {
        self.line.spans.insert(0, Span::raw("  "));
        self.content = self.content.map(|range| range.start + 1..range.end + 1);
        self
    }

    /// Render and extract from the same graphemes, clipped to visible cells.
    fn visit(
        &self,
        area: Rect,
        y: u16,
        range: Option<(Point, Point)>,
        mut visit: impl FnMut(u16, StyledGrapheme<'_>, bool),
    ) {
        let mut x = area.x;
        for (index, span) in self.line.spans.iter().enumerate() {
            for g in span.styled_graphemes(self.line.style) {
                // A transcript can contain terminal controls from tool output.
                if g.symbol.starts_with(char::is_control) {
                    continue;
                }
                let width = g.symbol.width() as u16;
                if width == 0 || width > area.width {
                    continue;
                }
                if width > area.right() - x {
                    return;
                }
                let selected = range.is_some_and(|(first, last)| {
                    (y, x + width - 1) >= first
                        && (y, x) <= last
                        && self.content.as_ref().is_some_and(|r| r.contains(&index))
                });
                visit(x, g, selected);
                x += width;
            }
        }
    }

    /// wrap_styled always emits a prefix span. Only a first-row Markdown
    /// marker (for instance a list number) is part of the selected text.
    pub fn wrapped(lines: Vec<Line<'static>>, keep_marker: bool) -> impl Iterator<Item = Self> {
        lines
            .into_iter()
            .enumerate()
            .map(move |(i, line)| Self::inset(line, usize::from(i > 0 || !keep_marker), 0, i > 0))
    }
}

// Row first for reading order, independent of drag direction.
type Point = (u16, u16);

#[derive(Default)]
pub struct Selection {
    area: Rect,
    rows: Vec<Row>,
    drag: Option<(Point, Point)>,
    moved: bool,
}

impl Selection {
    pub fn area(&self) -> Rect {
        self.area
    }

    /// The work row under a plain click: pressed and released on one cell.
    pub fn clicked_work(&self, x: u16, y: u16) -> Option<usize> {
        let (start, end) = self.drag?;
        if self.moved || start != end || start != (y, x) {
            return None;
        }
        let row = usize::from(y.checked_sub(self.area.top())?);
        self.rows.get(row)?.work
    }

    pub fn start(&mut self, x: u16, y: u16) -> bool {
        if !self.area.contains((x, y).into()) {
            return self.cancel();
        }
        self.moved = false;
        self.drag = Some(((y, x), (y, x)));
        true
    }

    pub fn drag(&mut self, x: u16, y: u16) -> bool {
        let Some((_, end)) = self.drag.as_mut() else {
            return false;
        };
        let next = (y, x);
        if *end == next {
            return false;
        }
        self.moved = true;
        *end = next;
        true
    }

    pub fn cancel(&mut self) -> bool {
        self.drag.take().is_some()
    }

    fn range(&self) -> Option<(Point, Point)> {
        let (a, b) = self.drag?;
        (a != b).then_some((a.min(b), a.max(b)))
    }

    pub fn finish(&mut self, x: u16, y: u16) -> Option<String> {
        self.drag(x, y);
        let range = self.range();
        self.cancel();
        let (first, last) = range?;
        let mut text = String::new();
        for (row, y) in self.rows.iter().zip(self.area.top()..self.area.bottom()) {
            if !(first.0..=last.0).contains(&y) || row.content.is_none() {
                continue;
            }
            if !row.continued && !text.is_empty() {
                text.push('\n');
            }
            row.visit(self.area, y, range, |_, g, selected| {
                if selected {
                    text.push_str(g.symbol);
                }
            });
        }
        text.truncate(text.trim_end_matches('\n').len());
        (!text.trim().is_empty()).then_some(text)
    }

    pub(super) fn render(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        rows: impl FnOnce() -> Vec<Row>,
    ) {
        if area.width != self.area.width || area.height < self.area.height {
            self.cancel();
        }
        if self.drag.is_none() {
            self.rows = rows();
            self.area = area;
        }
        let range = self.range();
        let buffer = frame.buffer_mut();
        for (row, y) in self.rows.iter().zip(self.area.top()..self.area.bottom()) {
            row.visit(self.area, y, range, |x, g, selected| {
                let style = if selected {
                    g.style.reversed()
                } else {
                    g.style
                };
                buffer[(x, y)].set_symbol(g.symbol).set_style(style);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{App, Cell};
    use crate::config::Config;
    use crate::session::manager::SessionManager;
    use ratatui::backend::TestBackend;

    fn setup(text: &str, width: u16) -> (App, Terminal<TestBackend>, Selection) {
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.cells = vec![Cell::Assistant(text.into())];
        let mut terminal = Terminal::new(TestBackend::new(width, 32)).unwrap();
        let mut selection = Selection::default();
        terminal
            .draw(|f| crate::ui::render(f, &app, &mut selection))
            .unwrap();
        (app, terminal, selection)
    }

    fn find_row(terminal: &Terminal<TestBackend>, text: &str) -> u16 {
        let buffer = terminal.backend().buffer();
        buffer
            .content
            .chunks(buffer.area.width as usize)
            .position(|row| {
                row.iter()
                    .map(|cell| cell.symbol())
                    .collect::<String>()
                    .contains(text)
            })
            .unwrap_or_else(|| panic!("missing {text:?}")) as u16
    }

    #[test]
    fn reverse_drag_includes_whole_graphemes_and_highlights_what_is_copied() {
        let (app, mut terminal, mut s) = setup("a界e\u{301}🧑‍💻z", 40);
        let y = find_row(&terminal, "a界");
        assert!(s.start(4, y));
        assert!(s.drag(2, y));
        terminal
            .draw(|f| crate::ui::render(f, &app, &mut s))
            .unwrap();
        let buffer = terminal.backend().buffer();
        // The backend emits only the leading cell of each wide grapheme.
        for x in [0, 1, 3, 4, 6] {
            assert_eq!(
                buffer[(x, y)].modifier.contains(Modifier::REVERSED),
                (1..=5).contains(&x),
                "column {x}"
            );
        }
        assert_eq!(s.finish(2, y).as_deref(), Some("界e\u{301}🧑‍💻"));
        assert!(!s.cancel());
    }

    #[test]
    fn release_can_arrive_without_a_drag_frame_and_joins_only_soft_wraps() {
        let text = "alpha **bravo** charlie delta echo supercalifragilisticexpialidocious\nnext\n\n- one two three four five six";
        let (_, terminal, mut s) = setup(text, 20);
        let y = find_row(&terminal, "alpha");
        s.start(0, y);
        assert_eq!(s.finish(19, find_row(&terminal, "six")).unwrap(),
            "alpha bravo charlie delta echo supercalifragilisticexpialidocious\nnext\n\n• one two three four five six");
    }

    #[test]
    fn copy_code_keeps_indent_and_blank_lines_but_skips_box_and_padding() {
        let code = "    let variable_name = 12345;\n\n    x();";
        let text = format!("~~~rust\n{code}\n~~~");
        let (_, terminal, mut s) = setup(&text, 26);
        let top = find_row(&terminal, "╭─ rust");
        let bottom = find_row(&terminal, "x();") + 1;
        s.start(25, bottom);
        assert_eq!(s.finish(0, top).as_deref(), Some(code));
        s.start(0, top);
        assert_eq!(s.finish(19, top), None);
        s.start(13, bottom - 1);
        assert_eq!(s.finish(24, bottom - 1), None);
    }

    #[test]
    fn copied_prompt_preserves_explicit_newlines_and_skips_the_prompt_gutter() {
        let (mut app, mut terminal, mut s) = setup("first", 26);
        let text = "start of the long first line\n    second line\n\nend";
        app.cells = vec![Cell::User(text.into())];
        terminal
            .draw(|f| crate::ui::render(f, &app, &mut s))
            .unwrap();
        s.start(0, find_row(&terminal, "start"));
        assert_eq!(
            s.finish(25, find_row(&terminal, "end")).as_deref(),
            Some(text)
        );
    }

    #[test]
    fn session_header_copy_omits_borders_and_alignment_padding() {
        let (_, terminal, mut s) = setup("hello", 80);
        let y = find_row(&terminal, "chatTUI");
        s.start(0, y - 1);
        assert_eq!(
            s.finish(79, y).unwrap(),
            format!(">_< chatTUI (v{})", crate::app::VERSION)
        );
    }

    #[test]
    fn multiple_turns_copy_from_the_scrolled_view_without_gutters_or_newer_text() {
        let (mut app, mut terminal, mut s) = setup("first", 32);
        app.cells = vec![
            Cell::User("prompt".into()),
            Cell::Assistant("answer".into()),
            Cell::Assistant("newer\n".repeat(30)),
        ];
        app.scroll_from_bottom = 20;
        terminal
            .draw(|f| crate::ui::render(f, &app, &mut s))
            .unwrap();
        s.start(0, find_row(&terminal, "prompt"));
        assert_eq!(
            s.finish(30, find_row(&terminal, "answer")).as_deref(),
            Some("prompt\n\nanswer")
        );
    }

    #[test]
    fn copied_text_excludes_terminal_controls_and_expands_displayed_tabs() {
        let (_, terminal, mut s) = setup("ab\u{1b}cd\u{7}ef", 40);
        let y = find_row(&terminal, "ab");
        s.start(0, y);
        assert_eq!(s.finish(25, y).as_deref(), Some("abcdef"));
        let (_, terminal, mut s) = setup("~~~\n\tx\n~~~", 40);
        let y = find_row(&terminal, "    x");
        s.start(0, y);
        assert_eq!(s.finish(25, y).as_deref(), Some("    x"));
    }

    #[test]
    fn viewport_clips_hidden_text_and_resize_cancels_a_drag() {
        let (app, mut terminal, mut s) = setup("0123456789abcde", 10);
        let y = find_row(&terminal, "01234");
        s.start(0, y);
        assert_eq!(s.finish(40, y).as_deref(), Some("0123456789"));
        s.start(0, y);
        terminal.backend_mut().resize(40, 32);
        terminal
            .draw(|f| crate::ui::render(f, &app, &mut s))
            .unwrap();
        assert_eq!(s.finish(12, y), None);
    }

    #[test]
    fn a_plain_click_reports_its_work_row_and_a_drag_does_not() {
        use crate::session::manager::WorkRecord;
        let mut app = App::new(Config::default(), SessionManager::for_tests());
        app.cells = vec![
            Cell::User("ask".into()),
            Cell::Work {
                record: WorkRecord {
                    elapsed_ms: 61_000,
                    finished_at: 0,
                },
                expanded: false,
                children: 0,
            },
            Cell::Assistant("answer".into()),
        ];
        let mut terminal = Terminal::new(TestBackend::new(40, 30)).unwrap();
        let mut s = Selection::default();
        terminal
            .draw(|f| crate::ui::render(f, &app, &mut s))
            .unwrap();
        let y = find_row(&terminal, "Worked for 1m 01s");
        s.start(0, y);
        assert_eq!(s.clicked_work(0, y), Some(1));
        assert_eq!(s.clicked_work(0, y + 1), None);
        s.drag(5, y);
        assert_eq!(s.clicked_work(5, y), None);
        s.drag(0, y);
        assert_eq!(s.clicked_work(0, y), None);
    }

    #[test]
    fn clicks_blanks_and_the_composer_do_not_copy() {
        let (_, terminal, mut s) = setup("hi", 30);
        let y = find_row(&terminal, "hi");
        assert!(!s.start(0, 30));
        assert!(!s.drag(2, y));
        assert_eq!(s.finish(1, y), None);
        s.start(0, y);
        assert_eq!(s.finish(0, y), None);
        s.start(10, y);
        assert_eq!(s.finish(25, y), None);
        s.start(0, y);
        assert_eq!(s.finish(99, 99).as_deref(), Some("hi"));
    }

    #[test]
    fn drag_freezes_the_visible_transcript_even_as_the_stream_finishes() {
        let (mut app, mut terminal, mut s) = setup("first", 32);
        app.streaming = true;
        app.response = "original".into();
        terminal
            .draw(|f| crate::ui::render(f, &app, &mut s))
            .unwrap();
        let y = find_row(&terminal, "original");
        s.start(0, y);
        s.drag(7, y);
        app.streaming = false;
        app.response = "changed".into();
        terminal
            .draw(|f| crate::ui::render(f, &app, &mut s))
            .unwrap();
        assert_eq!(find_row(&terminal, "original"), y);
        assert_eq!(s.finish(7, y).as_deref(), Some("original"));
        terminal
            .draw(|f| crate::ui::render(f, &app, &mut s))
            .unwrap();
        assert_eq!(find_row(&terminal, "changed"), y);
    }
}
