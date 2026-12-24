//! Fenced code block extraction for the copy-code overlay, using the same
//! `pulldown-cmark` parser as the transcript so both agree on what a code
//! block is (``` and ~~~ fences, longer fences around nested ones).

use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};

/// One code block found in a message.
pub struct CodeBlock {
    /// Language from the opening fence ("" when absent or indented).
    pub lang: String,
    /// The code inside the block, without the final newline.
    pub code: String,
}

/// Extract code blocks in order of appearance. An unclosed fence runs to the
/// end of the text, so streamed code can be copied while it is still being
/// generated.
pub fn extract(src: &str) -> Vec<CodeBlock> {
    let mut blocks = Vec::new();
    let mut current: Option<CodeBlock> = None;
    for event in Parser::new(src) {
        match event {
            Event::Start(Tag::CodeBlock(kind)) => {
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => {
                        info.split_whitespace().next().unwrap_or("").to_string()
                    }
                    CodeBlockKind::Indented => String::new(),
                };
                current = Some(CodeBlock { lang, code: String::new() });
            }
            Event::Text(text) => {
                if let Some(block) = &mut current {
                    block.code.push_str(&text);
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some(mut block) = current.take() {
                    if block.code.ends_with('\n') {
                        block.code.pop();
                    }
                    blocks.push(block);
                }
            }
            _ => {}
        }
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_multiple_blocks_with_languages() {
        let src = "intro\n```rust\nlet x = 1;\nlet y = 2;\n```\nmiddle\n```\nplain\n```\n";
        let blocks = extract(src);
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].lang, "rust");
        assert_eq!(blocks[0].code, "let x = 1;\nlet y = 2;");
        assert_eq!(blocks[1].lang, "");
        assert_eq!(blocks[1].code, "plain");
    }

    #[test]
    fn unclosed_fence_still_yields_code() {
        let blocks = extract("```py\nprint(1)\nprint(2)");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].lang, "py");
        assert_eq!(blocks[0].code, "print(1)\nprint(2)");
    }

    #[test]
    fn indentation_is_preserved() {
        let blocks = extract("```\n  indented\n    more\n```");
        assert_eq!(blocks[0].code, "  indented\n    more");
    }

    #[test]
    fn tilde_fences_and_nested_fences_are_one_block_each() {
        let blocks = extract("~~~sh\nls\n~~~\n\n````md\n```js\nx\n```\n````");
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].lang, "sh");
        assert_eq!(blocks[0].code, "ls");
        assert_eq!(blocks[1].lang, "md");
        assert_eq!(blocks[1].code, "```js\nx\n```");
    }
}
