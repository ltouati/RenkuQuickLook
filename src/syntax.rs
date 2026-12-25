// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Zero-dependency lightweight syntax & Markdown highlighter for Quick Look.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Plain,
    Markdown,
    Rust,
    Cxx,
    Python,
    Shell,
    Json,
    Toml,
}

impl Language {
    pub fn from_extension(ext: &str) -> Self {
        match ext.to_ascii_lowercase().as_str() {
            "md" | "markdown" => Self::Markdown,
            "rs" => Self::Rust,
            "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "rdef" => Self::Cxx,
            "py" => Self::Python,
            "sh" | "bash" | "zsh" | "recipe" => Self::Shell,
            "json" => Self::Json,
            "toml" | "ini" | "conf" | "yaml" | "yml" => Self::Toml,
            _ => Self::Plain,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Plain => "Plain Text",
            Self::Markdown => "Markdown",
            Self::Rust => "Rust",
            Self::Cxx => "C / C++",
            Self::Python => "Python",
            Self::Shell => "Shell Script",
            Self::Json => "JSON",
            Self::Toml => "Config",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Normal,
    Heading,
    Keyword,
    StringLit,
    Comment,
    Number,
    Bullet,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightSpan {
    pub text: String,
    pub kind: TokenKind,
}

/// Highlights a single line into semantic `HighlightSpan` runs.
pub fn highlight_line(line: &str, lang: Language) -> Vec<HighlightSpan> {
    if line.is_empty() {
        return Vec::new();
    }
    let trimmed = line.trim_start();
    match lang {
        Language::Markdown => {
            if trimmed.starts_with('#') {
                return vec![HighlightSpan {
                    text: line.to_string(),
                    kind: TokenKind::Heading,
                }];
            }
            if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("> ") {
                let lead_len = line.len() - trimmed.len() + 2;
                return vec![
                    HighlightSpan {
                        text: line[..lead_len].to_string(),
                        kind: TokenKind::Bullet,
                    },
                    HighlightSpan {
                        text: line[lead_len..].to_string(),
                        kind: TokenKind::Normal,
                    },
                ];
            }
            if trimmed.starts_with("```") {
                return vec![HighlightSpan {
                    text: line.to_string(),
                    kind: TokenKind::Comment,
                }];
            }
            vec![HighlightSpan {
                text: line.to_string(),
                kind: TokenKind::Normal,
            }]
        }
        Language::Plain => vec![HighlightSpan {
            text: line.to_string(),
            kind: TokenKind::Normal,
        }],
        _ => tokenize_code_line(line, lang),
    }
}

fn is_keyword(word: &str, lang: Language) -> bool {
    match lang {
        Language::Rust => matches!(
            word,
            "fn" | "let" | "mut" | "pub" | "struct" | "enum" | "impl" | "trait" | "for" | "in"
                | "while" | "loop" | "if" | "else" | "match" | "return" | "use" | "mod" | "const"
                | "static" | "where" | "async" | "await" | "true" | "false" | "Self" | "self"
        ),
        Language::Cxx => matches!(
            word,
            "int" | "void" | "char" | "bool" | "float" | "double" | "uint8_t" | "uint32_t"
                | "int32_t" | "size_t" | "class" | "struct" | "enum" | "namespace" | "public"
                | "private" | "protected" | "virtual" | "override" | "const" | "static" | "return"
                | "if" | "else" | "for" | "while" | "switch" | "case" | "break" | "nullptr"
                | "true" | "false" | "resource"
        ),
        Language::Python => matches!(
            word,
            "def" | "class" | "import" | "from" | "as" | "if" | "elif" | "else" | "for" | "in"
                | "while" | "return" | "with" | "try" | "except" | "True" | "False" | "None"
        ),
        Language::Shell => matches!(
            word,
            "if" | "then" | "else" | "elif" | "fi" | "for" | "in" | "do" | "done" | "case"
                | "esac" | "while" | "function" | "export" | "local" | "exit" | "return"
        ),
        Language::Json | Language::Toml => matches!(word, "true" | "false" | "null"),
        _ => false,
    }
}

fn tokenize_code_line(line: &str, lang: Language) -> Vec<HighlightSpan> {
    let mut spans = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;

    let hash_comment = matches!(lang, Language::Python | Language::Shell | Language::Toml);
    let slash_comment = matches!(lang, Language::Rust | Language::Cxx);

    while i < bytes.len() {
        let b = bytes[i];
        // Line comments
        if (hash_comment && b == b'#')
            || (slash_comment && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/')
        {
            spans.push(HighlightSpan {
                text: line[i..].to_string(),
                kind: TokenKind::Comment,
            });
            break;
        }
        // Quoted strings
        if b == b'"' || (b == b'\'' && !matches!(lang, Language::Rust)) {
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            spans.push(HighlightSpan {
                text: line[start..i].to_string(),
                kind: TokenKind::StringLit,
            });
            continue;
        }
        // Identifiers & keywords
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            let kind = if is_keyword(word, lang) {
                TokenKind::Keyword
            } else {
                TokenKind::Normal
            };
            spans.push(HighlightSpan {
                text: word.to_string(),
                kind,
            });
            continue;
        }
        // Numbers
        if b.is_ascii_digit() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_hexdigit() || matches!(bytes[i], b'x' | b'X' | b'.' | b'_'))
            {
                i += 1;
            }
            spans.push(HighlightSpan {
                text: line[start..i].to_string(),
                kind: TokenKind::Number,
            });
            continue;
        }
        // Other single UTF-8 character
        let ch = line[i..].chars().next().unwrap_or(' ');
        let next = i + ch.len_utf8();
        if let Some(last) = spans.last_mut()
            && last.kind == TokenKind::Normal
        {
            last.text.push_str(&line[i..next]);
        } else {
            spans.push(HighlightSpan {
                text: line[i..next].to_string(),
                kind: TokenKind::Normal,
            });
        }
        i = next;
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_rust_keywords_strings_numbers_and_comments() {
        let spans = highlight_line("let count = 42; // answer", Language::Rust);
        assert!(spans.iter().any(|s| s.text == "let" && s.kind == TokenKind::Keyword));
        assert!(spans.iter().any(|s| s.text == "42" && s.kind == TokenKind::Number));
        assert!(spans.iter().any(|s| s.text == "// answer" && s.kind == TokenKind::Comment));

        let str_spans = highlight_line("const S: &str = \"hello \\\"world\\\"\";", Language::Rust);
        assert!(str_spans.iter().any(|s| s.kind == TokenKind::StringLit));
    }

    #[test]
    fn highlights_markdown_headings_and_bullets() {
        let h = highlight_line("## Quick Look", Language::Markdown);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].kind, TokenKind::Heading);

        let b = highlight_line("  - Fast preview", Language::Markdown);
        assert_eq!(b[0].kind, TokenKind::Bullet);
        assert_eq!(b[1].text, "Fast preview");
    }
}
