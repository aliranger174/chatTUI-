//! Markdown for assistant messages, parsed with `pulldown-cmark`: bold
//! headings, `•` bullets and numbered lists with hanging indents, `▌`
//! blockquotes, inline emphasis and code, link labels, and shaded code boxes.
//! Line breaks inside a paragraph are kept, as chat models expect.

use crate::ui::selection::Row;
use crate::ui::theme::{self, wrap_styled};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag};
use ratatui::prelude::*;

pub(super) fn render(src: &str, width: usize) -> Vec<Row> {
    let mut renderer = Renderer {
        width,
        ..Renderer::default()
    };
    for event in Parser::new_ext(src, Options::ENABLE_STRIKETHROUGH) {
        renderer.event(event);
    }
    renderer.flush();
    renderer.out
}

/// What a `Start` opened, so the matching `End` knows what to close.
enum Open {
    Paragraph,
    Heading,
    Quote,
    Code,
    List,
    Item,
    Emphasis,
    Strong,
    Strike,
    Link,
    Other,
}

struct ListLevel {
    /// Next number for an ordered list, `None` for bullets.
    next: Option<u64>,
    /// Cell width of this level's marker, the indent of wrapped rows.
    indent: usize,
}

#[derive(Default)]
struct Renderer {
    width: usize,
    out: Vec<Row>,
    spans: Vec<Span<'static>>,
    open: Vec<Open>,
    lists: Vec<ListLevel>,
    /// The marker of a list item whose first row is not drawn yet.
    marker: Option<String>,
    quote: usize,
    heading: Option<HeadingLevel>,
    strong: usize,
    emphasis: usize,
    strike: usize,
    link: usize,
    /// `(language, code)` of the code block being read.
    code: Option<(String, String)>,
}

impl Renderer {
    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(_) => self.end(),
            Event::Text(text) => match &mut self.code {
                Some((_, code)) => code.push_str(&text),
                None => self.push_text(&text),
            },
            Event::Code(code) => {
                let style = self.style().fg(theme::ACCENT);
                self.spans.push(Span::styled(code.to_string(), style));
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                for line in html.lines() {
                    self.push_text(line);
                    if html.contains('\n') {
                        self.flush();
                    }
                }
            }
            Event::SoftBreak | Event::HardBreak => self.flush(),
            Event::Rule => {
                self.flush();
                self.gap();
                let rule = "─".repeat(24.min(self.width.max(1)));
                self.out
                    .push(Row::decoration(Line::styled(rule, theme::dim())));
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag<'_>) {
        let open = match tag {
            Tag::Paragraph => {
                self.flush();
                if self.marker.is_none() {
                    self.gap();
                }
                Open::Paragraph
            }
            Tag::Heading { level, .. } => {
                self.flush();
                self.gap();
                self.heading = Some(level);
                Open::Heading
            }
            Tag::BlockQuote(_) => {
                self.flush();
                if self.quote == 0 {
                    self.gap();
                }
                self.quote += 1;
                Open::Quote
            }
            Tag::CodeBlock(kind) => {
                self.flush();
                self.gap();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_string()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some((lang, String::new()));
                Open::Code
            }
            Tag::List(start) => {
                self.flush();
                if self.lists.is_empty() {
                    self.gap();
                }
                self.lists.push(ListLevel { next: start, indent: 2 });
                Open::List
            }
            Tag::Item => {
                self.flush();
                if let Some(level) = self.lists.last_mut() {
                    let marker = match &mut level.next {
                        Some(number) => {
                            *number += 1;
                            format!("{}. ", *number - 1)
                        }
                        None => "• ".to_string(),
                    };
                    level.indent = theme::cell_width(&marker);
                    self.marker = Some(marker);
                }
                Open::Item
            }
            Tag::Emphasis => {
                self.emphasis += 1;
                Open::Emphasis
            }
            Tag::Strong => {
                self.strong += 1;
                Open::Strong
            }
            Tag::Strikethrough => {
                self.strike += 1;
                Open::Strike
            }
            Tag::Link { .. } => {
                self.link += 1;
                Open::Link
            }
            _ => Open::Other,
        };
        self.open.push(open);
    }

    fn end(&mut self) {
        match self.open.pop() {
            Some(Open::Paragraph | Open::Item) => self.flush(),
            Some(Open::Heading) => {
                self.flush();
                self.heading = None;
            }
            Some(Open::Quote) => {
                self.flush();
                self.quote = self.quote.saturating_sub(1);
            }
            Some(Open::Code) => {
                if let Some((lang, code)) = self.code.take() {
                    self.code_box(&lang, &code);
                }
            }
            Some(Open::List) => {
                self.flush();
                self.lists.pop();
            }
            Some(Open::Emphasis) => self.emphasis = self.emphasis.saturating_sub(1),
            Some(Open::Strong) => self.strong = self.strong.saturating_sub(1),
            Some(Open::Strike) => self.strike = self.strike.saturating_sub(1),
            Some(Open::Link) => self.link = self.link.saturating_sub(1),
            Some(Open::Other) | None => {}
        }
    }

    fn style(&self) -> Style {
        let mut style = Style::new();
        if self.quote > 0 {
            style = style.dim().italic();
        }
        match self.heading {
            Some(HeadingLevel::H1 | HeadingLevel::H2) => style = style.bold().underlined(),
            Some(_) => style = style.bold(),
            None => {}
        }
        if self.strong > 0 {
            style = style.bold();
        }
        if self.emphasis > 0 {
            style = style.italic();
        }
        if self.strike > 0 {
            style = style.crossed_out();
        }
        if self.link > 0 {
            style = style.underlined();
        }
        style
    }

    fn push_text(&mut self, text: &str) {
        let style = self.style();
        self.spans.push(Span::styled(text.to_string(), style));
    }

    /// The prefix of a block's first row and of its wrapped rows.
    fn prefixes(&self) -> (Span<'static>, Span<'static>) {
        let mut base = "▌ ".repeat(self.quote);
        if let Some((_, outer)) = self.lists.split_last() {
            for level in outer {
                base.push_str(&" ".repeat(level.indent));
            }
        }
        let indent = self.lists.last().map_or(0, |level| level.indent);
        let cont = format!("{base}{}", " ".repeat(indent));
        let first = match &self.marker {
            Some(marker) => format!("{base}{marker}"),
            None => cont.clone(),
        };
        let style = if self.quote > 0 { theme::dim() } else { Style::new() };
        (Span::styled(first, style), Span::styled(cont, style))
    }

    /// Draw the pending inline spans as wrapped rows.
    fn flush(&mut self) {
        if self.spans.is_empty() && self.marker.is_none() {
            return;
        }
        let (first, cont) = self.prefixes();
        let spans = std::mem::take(&mut self.spans);
        self.out.extend(Row::wrapped(
            wrap_styled(spans, self.width, first, cont),
            true,
        ));
        self.marker = None;
    }

    /// One blank line between blocks, never two and never at the top.
    fn gap(&mut self) {
        if self
            .out
            .last()
            .is_some_and(|line| theme::line_width(&line.line) > 0)
        {
            self.out.push(Line::from("").into());
        }
    }

    fn code_box(&mut self, lang: &str, code: &str) {
        self.out
            .push(Row::decoration(code_header(lang, self.width)));
        let code = code.strip_suffix('\n').unwrap_or(code);
        for line in code.split('\n') {
            self.out.extend(code_body(line, self.width));
        }
        self.out.push(Row::decoration(code_footer(self.width)));
    }
}

/// Top of a code box: `╭─ rust ─────────────── ctrl+g to copy ╮`, exactly
/// `width` cells wide like the body rows and the footer.
fn code_header(lang: &str, width: usize) -> Line<'static> {
    let inner = width.saturating_sub(2);
    let label = if lang.is_empty() { "code" } else { lang };
    let left = format!("─ {label} ");
    let hint = " ctrl+g to copy ";
    let left_w = theme::cell_width(&left);
    let hint_w = theme::cell_width(hint);
    let mut spans = vec![Span::styled("╭", theme::dim())];
    if left_w + hint_w < inner {
        spans.push(Span::styled(left, Style::new().bold()));
        spans.push(Span::styled("─".repeat(inner - left_w - hint_w), theme::dim()));
        spans.push(Span::styled(hint, theme::dim()));
    } else if left_w < inner {
        spans.push(Span::styled(left, Style::new().bold()));
        spans.push(Span::styled("─".repeat(inner - left_w), theme::dim()));
    } else {
        spans.push(Span::styled("─".repeat(inner), theme::dim()));
    }
    spans.push(Span::styled("╮", theme::dim()));
    Line::from(spans)
}

/// One code line inside the box: `│ code… │` on a shaded band, `width` cells
/// wide. Tabs become four spaces (a raw tab jumps past the border); long
/// lines wrap inside the band.
fn code_body(line: &str, width: usize) -> Vec<Row> {
    let shade = Style::new().bg(Color::DarkGray);
    let band = width.saturating_sub(4).max(1);
    let rows = wrap_styled(
        vec![Span::styled(line.replace('\t', "    "), shade)],
        band,
        Span::raw(""),
        Span::raw(""),
    );
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| {
            let pad = band.saturating_sub(theme::line_width(&row));
            let mut spans = vec![Span::styled("│", theme::dim()), Span::styled(" ", shade)];
            spans.extend(row.spans);
            spans.push(Span::styled(" ".repeat(pad + 1), shade));
            spans.push(Span::styled("│", theme::dim()));
            Row::inset(Line::from(spans), 2, 2, index > 0)
        })
        .collect()
}

/// Bottom of a code box: `╰─────────────────────╯`.
fn code_footer(width: usize) -> Line<'static> {
    let inner = width.saturating_sub(2);
    Line::from(vec![
        Span::styled("╰", theme::dim()),
        Span::styled("─".repeat(inner), theme::dim()),
        Span::styled("╯", theme::dim()),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: &[Row]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.line
                    .spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    fn span<'a>(lines: &'a [Row], text: &str) -> &'a Span<'static> {
        lines
            .iter()
            .flat_map(|line| line.line.spans.iter())
            .find(|span| span.content.contains(text))
            .unwrap_or_else(|| panic!("no span with {text:?}"))
    }

    #[test]
    fn bullets_use_the_dot_glyph_and_hanging_indent() {
        let lines = render("- first item\n- second item", 40);
        let text = plain(&lines);
        assert_eq!(text[0], "• first item");
        assert_eq!(text[1], "• second item");
    }

    #[test]
    fn ordered_and_nested_lists_keep_their_markers_and_indent() {
        let text = plain(&render("1. one\n2. two\n   - inner", 40));
        assert_eq!(text, vec!["1. one", "2. two", "   • inner"]);
    }

    #[test]
    fn headings_and_code_blocks_render() {
        let lines = render("## Title\n```rust\nlet x = 1;\n```\ndone", 40);
        let text = plain(&lines);
        assert_eq!(text[0], "Title");
        assert!(text.iter().any(|l| l.contains("let x = 1;")));
        assert_eq!(text.last().unwrap(), "done");
    }

    #[test]
    fn heading_levels_one_and_two_are_underlined_three_is_not() {
        let lines = render("## Two\n\n### Three", 40);
        assert!(span(&lines, "Two").style.add_modifier.contains(Modifier::UNDERLINED));
        let three = span(&lines, "Three").style.add_modifier;
        assert!(three.contains(Modifier::BOLD));
        assert!(!three.contains(Modifier::UNDERLINED));
    }

    #[test]
    fn code_blocks_get_header_and_border() {
        let lines = render("```rust\nlet x = 1;\n```", 40);
        let text = plain(&lines);
        assert!(text[0].starts_with('╭'));
        assert!(text[0].contains("rust"));
        assert!(text
            .iter()
            .any(|l| l.contains('│') && l.contains("let x = 1;")));
        assert!(text.last().unwrap().starts_with('╰'));
    }

    #[test]
    fn every_row_of_a_code_box_is_exactly_as_wide_as_the_terminal() {
        for width in [20, 40, 80] {
            let lines = render("```rust\nlet x = 1;\nfn long_function_name_that_wraps() {}\n```", width);
            for line in &lines {
                assert_eq!(theme::line_width(&line.line), width, "{:?}", plain(&lines));
            }
        }
    }

    #[test]
    fn tabs_and_fence_variants_in_code_are_kept() {
        let text = plain(&render("~~~\n\tx\n~~~", 40));
        assert!(text.iter().any(|l| l.contains("    x")), "{text:?}");
        let text = plain(&render("````md\n```\ninner\n```\n````", 40));
        assert_eq!(text.iter().filter(|l| l.starts_with('╭')).count(), 1, "{text:?}");
        assert!(text.iter().any(|l| l.contains("```")));
    }

    #[test]
    fn multiple_code_blocks_each_get_a_box() {
        let lines = render("```a\n1\n```\ntext\n```\n2\n```", 40);
        let text = plain(&lines);
        let headers = text.iter().filter(|l| l.starts_with('╭')).count();
        let footers = text.iter().filter(|l| l.starts_with('╰')).count();
        assert_eq!(headers, 2);
        assert_eq!(footers, 2);
    }

    #[test]
    fn inline_styles_are_applied() {
        let lines = render("**bold** and `code`", 40);
        assert!(span(&lines, "bold").style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(span(&lines, "code").style.fg, Some(theme::ACCENT));
    }

    #[test]
    fn a_star_inside_inline_code_does_not_italicize_the_rest() {
        let lines = render("`a*b` then plain", 40);
        assert!(!span(&lines, "plain").style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn links_parse_to_label() {
        let text = plain(&render("see [docs](https://example.com) now", 40));
        assert_eq!(text, vec!["see docs now"]);
    }

    #[test]
    fn single_line_breaks_inside_a_paragraph_are_kept() {
        assert_eq!(plain(&render("line one\nline two", 40)), vec!["line one", "line two"]);
    }

    #[test]
    fn long_paragraphs_wrap_with_cont_indent() {
        let lines = render("word ".repeat(40).trim_end(), 20);
        assert!(lines.len() > 1);
    }
}
