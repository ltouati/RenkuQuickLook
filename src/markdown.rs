// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Pure-Rust CommonMark + GFM Markdown AST builder for Quick Look rich rendering,
//! delegating fenced code blocks to `syntect` + `two-face`.

use crate::syntax::{HighlightSpan, highlight_code_snippet};
use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// Maximum rendered lines inside a single Markdown fenced code block.
const MAX_CODE_BLOCK_LINES: usize = 120;
/// Hard caps on Markdown table dimensions to prevent unbounded layout explosion.
const MAX_MD_TABLE_COLS: usize = 24;
const MAX_MD_TABLE_ROWS: usize = 128;
/// Hard cap on inline text characters per block.
const MAX_BLOCK_INLINE_CHARS: usize = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlineStyle {
    Normal,
    Bold,
    Italic,
    BoldItalic,
    Code,
    Link,
    Strikethrough,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineRun {
    pub text: String,
    pub style: InlineStyle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListMarker {
    Bullet,
    Ordered(u64),
    Task { checked: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownBlock {
    Heading {
        level: u8,
        runs: Vec<InlineRun>,
    },
    Paragraph {
        runs: Vec<InlineRun>,
    },
    CodeBlock {
        language: String,
        lines: Vec<Vec<HighlightSpan>>,
    },
    ListItem {
        depth: u8,
        marker: ListMarker,
        runs: Vec<InlineRun>,
    },
    BlockQuote {
        runs: Vec<InlineRun>,
    },
    Table {
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    ThematicBreak,
}

#[derive(Default)]
struct InlineFlags {
    bold: u16,
    italic: u16,
    link: u16,
    strike: u16,
}

impl InlineFlags {
    fn current_style(&self) -> InlineStyle {
        if self.link > 0 {
            InlineStyle::Link
        } else if self.strike > 0 {
            InlineStyle::Strikethrough
        } else if self.bold > 0 && self.italic > 0 {
            InlineStyle::BoldItalic
        } else if self.bold > 0 {
            InlineStyle::Bold
        } else if self.italic > 0 {
            InlineStyle::Italic
        } else {
            InlineStyle::Normal
        }
    }
}

fn push_run(runs: &mut Vec<InlineRun>, text: &str, style: InlineStyle) {
    if text.is_empty() {
        return;
    }
    let current_len: usize = runs.iter().map(|r| r.text.len()).sum();
    if current_len >= MAX_BLOCK_INLINE_CHARS {
        return;
    }
    let remain = MAX_BLOCK_INLINE_CHARS - current_len;
    let slice = if text.len() > remain {
        &text[..text.floor_char_boundary(remain)]
    } else {
        text
    };
    if slice.is_empty() {
        return;
    }
    if let Some(last) = runs.last_mut()
        && last.style == style
        && style != InlineStyle::Code
    {
        last.text.push_str(slice);
    } else {
        runs.push(InlineRun {
            text: slice.to_string(),
            style,
        });
    }
}

fn heading_to_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// Parses CommonMark + GFM (tables, strikethrough, task lists) into bounded renderable blocks.
pub fn parse_markdown(input: &str, is_dark: bool, max_blocks: usize) -> Vec<MarkdownBlock> {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let parser = Parser::new_ext(input, options);

    let mut blocks: Vec<MarkdownBlock> = Vec::new();
    let mut flags = InlineFlags::default();
    let mut current_runs: Vec<InlineRun> = Vec::new();

    let mut heading_level: Option<u8> = None;
    let mut in_blockquote = 0usize;
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut in_list_item = false;
    let mut list_item_marker = ListMarker::Bullet;
    let mut list_item_depth = 0u8;

    let mut in_code_block = false;
    let mut code_lang = String::new();
    let mut code_buf = String::new();

    let mut in_table = false;
    let mut in_table_head = false;
    let mut table_headers: Vec<String> = Vec::new();
    let mut table_rows: Vec<Vec<String>> = Vec::new();
    let mut current_row: Vec<String> = Vec::new();
    let mut current_cell = String::new();

    let push_block = |blocks: &mut Vec<MarkdownBlock>, block: MarkdownBlock| {
        if blocks.len() < max_blocks {
            blocks.push(block);
        }
    };

    for event in parser {
        if blocks.len() >= max_blocks {
            break;
        }
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    current_runs.clear();
                    heading_level = Some(heading_to_u8(level));
                }
                Tag::Paragraph => {
                    if !in_list_item {
                        current_runs.clear();
                    }
                }
                Tag::BlockQuote(_) => {
                    in_blockquote = in_blockquote.saturating_add(1);
                    current_runs.clear();
                }
                Tag::List(first) => {
                    if in_list_item && !current_runs.is_empty() {
                        push_block(
                            &mut blocks,
                            MarkdownBlock::ListItem {
                                depth: list_item_depth,
                                marker: std::mem::replace(&mut list_item_marker, ListMarker::Bullet),
                                runs: std::mem::take(&mut current_runs),
                            },
                        );
                    }
                    list_stack.push(first);
                }
                Tag::Item => {
                    in_list_item = true;
                    current_runs.clear();
                    list_item_depth = list_stack.len().saturating_sub(1) as u8;
                    list_item_marker = match list_stack.last_mut() {
                        Some(Some(num)) => {
                            let current = *num;
                            *num = num.saturating_add(1);
                            ListMarker::Ordered(current)
                        }
                        _ => ListMarker::Bullet,
                    };
                }
                Tag::CodeBlock(kind) => {
                    in_code_block = true;
                    code_buf.clear();
                    code_lang = match kind {
                        CodeBlockKind::Fenced(lang) => lang.to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                }
                Tag::Table(_) => {
                    in_table = true;
                    table_headers.clear();
                    table_rows.clear();
                }
                Tag::TableHead => {
                    in_table_head = true;
                    current_row.clear();
                }
                Tag::TableRow => {
                    current_row.clear();
                }
                Tag::TableCell => {
                    current_cell.clear();
                }
                Tag::Strong => flags.bold = flags.bold.saturating_add(1),
                Tag::Emphasis => flags.italic = flags.italic.saturating_add(1),
                Tag::Strikethrough => flags.strike = flags.strike.saturating_add(1),
                Tag::Link { .. } => flags.link = flags.link.saturating_add(1),
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Heading(_) => {
                    let level = heading_level.take().unwrap_or(1);
                    if !current_runs.is_empty() {
                        push_block(
                            &mut blocks,
                            MarkdownBlock::Heading {
                                level,
                                runs: std::mem::take(&mut current_runs),
                            },
                        );
                    }
                }
                TagEnd::Paragraph => {
                    if in_list_item {
                        // Keep runs for ListItem flush on TagEnd::Item.
                    } else if in_blockquote > 0 {
                        if !current_runs.is_empty() {
                            push_block(
                                &mut blocks,
                                MarkdownBlock::BlockQuote {
                                    runs: std::mem::take(&mut current_runs),
                                },
                            );
                        }
                    } else if !current_runs.is_empty() {
                        push_block(
                            &mut blocks,
                            MarkdownBlock::Paragraph {
                                runs: std::mem::take(&mut current_runs),
                            },
                        );
                    }
                }
                TagEnd::BlockQuote(_) => {
                    in_blockquote = in_blockquote.saturating_sub(1);
                    if !current_runs.is_empty() {
                        push_block(
                            &mut blocks,
                            MarkdownBlock::BlockQuote {
                                runs: std::mem::take(&mut current_runs),
                            },
                        );
                    }
                }
                TagEnd::List(_) => {
                    list_stack.pop();
                }
                TagEnd::Item => {
                    if !current_runs.is_empty() {
                        push_block(
                            &mut blocks,
                            MarkdownBlock::ListItem {
                                depth: list_item_depth,
                                marker: std::mem::replace(&mut list_item_marker, ListMarker::Bullet),
                                runs: std::mem::take(&mut current_runs),
                            },
                        );
                    }
                    in_list_item = false;
                }
                TagEnd::CodeBlock => {
                    in_code_block = false;
                    let (language, lines) = highlight_code_snippet(
                        &code_lang,
                        &code_buf,
                        MAX_CODE_BLOCK_LINES,
                        is_dark,
                    );
                    push_block(&mut blocks, MarkdownBlock::CodeBlock { language, lines });
                    code_buf.clear();
                    code_lang.clear();
                }
                TagEnd::TableCell => {
                    let cell = current_cell.trim().chars().take(256).collect::<String>();
                    if in_table_head {
                        if table_headers.len() < MAX_MD_TABLE_COLS {
                            table_headers.push(cell);
                        }
                    } else if current_row.len() < MAX_MD_TABLE_COLS {
                        current_row.push(cell);
                    }
                    current_cell.clear();
                }
                TagEnd::TableHead => {
                    in_table_head = false;
                }
                TagEnd::TableRow => {
                    if !current_row.is_empty() && table_rows.len() < MAX_MD_TABLE_ROWS {
                        table_rows.push(std::mem::take(&mut current_row));
                    } else {
                        current_row.clear();
                    }
                }
                TagEnd::Table => {
                    in_table = false;
                    if !table_headers.is_empty() || !table_rows.is_empty() {
                        push_block(
                            &mut blocks,
                            MarkdownBlock::Table {
                                headers: std::mem::take(&mut table_headers),
                                rows: std::mem::take(&mut table_rows),
                            },
                        );
                    }
                }
                TagEnd::Strong => flags.bold = flags.bold.saturating_sub(1),
                TagEnd::Emphasis => flags.italic = flags.italic.saturating_sub(1),
                TagEnd::Strikethrough => flags.strike = flags.strike.saturating_sub(1),
                TagEnd::Link => flags.link = flags.link.saturating_sub(1),
                _ => {}
            },
            Event::Text(text) => {
                if in_code_block {
                    code_buf.push_str(&text);
                } else if in_table {
                    current_cell.push_str(&text);
                } else {
                    push_run(&mut current_runs, &text, flags.current_style());
                }
            }
            Event::Code(code) => {
                if in_table {
                    current_cell.push_str(&code);
                } else {
                    push_run(&mut current_runs, &code, InlineStyle::Code);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if in_code_block {
                    code_buf.push('\n');
                } else if in_table {
                    current_cell.push(' ');
                } else {
                    push_run(&mut current_runs, " ", flags.current_style());
                }
            }
            Event::TaskListMarker(checked) => {
                list_item_marker = ListMarker::Task { checked };
            }
            Event::Rule => {
                push_block(&mut blocks, MarkdownBlock::ThematicBreak);
            }
            _ => {}
        }
    }

    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn parses_headings_paragraphs_inline_styles_and_links() {
        let md = "# Main Title\n\n## Sub\n\nPlain **bold** *italic* `code` [Renku](https://renkuos.org) ~~old~~.\n";
        let blocks = parse_markdown(md, false, 200);
        assert!(matches!(
            &blocks[0],
            MarkdownBlock::Heading { level: 1, runs } if runs.iter().any(|r| r.text == "Main Title")
        ));
        assert!(matches!(
            &blocks[1],
            MarkdownBlock::Heading { level: 2, runs } if runs.iter().any(|r| r.text == "Sub")
        ));
        let MarkdownBlock::Paragraph { runs } = &blocks[2] else {
            panic!("expected paragraph, got {:?}", blocks[2]);
        };
        assert!(runs.iter().any(|r| r.text == "bold" && r.style == InlineStyle::Bold));
        assert!(runs.iter().any(|r| r.text == "italic" && r.style == InlineStyle::Italic));
        assert!(runs.iter().any(|r| r.text == "code" && r.style == InlineStyle::Code));
        assert!(runs.iter().any(|r| r.text == "Renku" && r.style == InlineStyle::Link));
        assert!(runs.iter().any(|r| r.text == "old" && r.style == InlineStyle::Strikethrough));
    }

    #[test]
    fn parses_fenced_code_blocks_with_syntect_highlighting() {
        let md = "```rust\npub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n```\n";
        let blocks = parse_markdown(md, false, 200);
        assert_eq!(blocks.len(), 1);
        let MarkdownBlock::CodeBlock { language, lines } = &blocks[0] else {
            panic!("expected CodeBlock, got {:?}", blocks[0]);
        };
        assert_eq!(language, "Rust");
        assert_eq!(lines.len(), 3);
        let colors: HashSet<u32> = lines[0].iter().map(|s| s.fg_rgb).collect();
        assert!(colors.len() >= 3, "code block should be syntax-highlighted");
    }

    #[test]
    fn parses_lists_tasklists_blockquotes_tables_and_rules() {
        let md = "\
- First item
- [x] Done task
- [ ] Open task

1. Step one
2. Step two

> Quoted wisdom

| Crate | Pure Rust |
| :--- | :--- |
| syntect | Yes |
| two-face | Yes |

---
";
        let blocks = parse_markdown(md, false, 200);
        assert!(blocks.iter().any(|b| matches!(b, MarkdownBlock::ListItem { marker: ListMarker::Bullet, .. })));
        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::ListItem { marker: ListMarker::Task { checked: true }, runs, .. }
                if runs.iter().any(|r| r.text.contains("Done task"))
        )));
        assert!(blocks.iter().any(|b| matches!(
            b,
            MarkdownBlock::ListItem { marker: ListMarker::Task { checked: false }, runs, .. }
                if runs.iter().any(|r| r.text.contains("Open task"))
        )));
        assert!(blocks.iter().any(|b| matches!(b, MarkdownBlock::ListItem { marker: ListMarker::Ordered(1), .. })));
        assert!(blocks.iter().any(|b| matches!(b, MarkdownBlock::BlockQuote { runs } if runs.iter().any(|r| r.text.contains("Quoted wisdom")))));
        assert!(blocks.iter().any(|b| matches!(b, MarkdownBlock::Table { headers, rows } if headers == &["Crate", "Pure Rust"] && rows.len() == 2)));
        assert!(blocks.iter().any(|b| matches!(b, MarkdownBlock::ThematicBreak)));

        // Ensure no Unicode ballot-box tofu glyphs (☐ / ☑ / ☒) are ever emitted in AST runs.
        for block in &blocks {
            if let MarkdownBlock::ListItem { runs, .. } = block {
                for run in runs {
                    assert!(
                        !run.text.chars().any(|c| matches!(c, '\u{2610}' | '\u{2611}' | '\u{2612}')),
                        "task list run unexpectedly contained Unicode ballot-box glyph: {:?}",
                        run.text
                    );
                }
            }
        }
    }

    #[test]
    fn respects_max_blocks_cap() {
        let md = "Paragraph one.\n\nParagraph two.\n\nParagraph three.\n\nParagraph four.\n";
        let blocks = parse_markdown(md, false, 2);
        assert_eq!(blocks.len(), 2);
    }
}
