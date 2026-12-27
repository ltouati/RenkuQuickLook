// Copyright 2026, RenkuOS Contributors.
// SPDX-License-Identifier: MIT

//! Syntax highlighting engine powered by pure-Rust `syntect` + `two-face`
//! (`fancy-regex`, 150+ languages, stateful multi-line highlighting, Light/Dark themes).

use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use syntect::easy::HighlightLines;
use syntect::highlighting::{Color, FontStyle, Theme};
use syntect::parsing::{SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;
use two_face::theme::{EmbeddedLazyThemeSet, EmbeddedThemeName};

/// Maximum single-line byte length fed into `fancy-regex` syntax grammars.
/// Longer lines (e.g. minified 64 KiB JS/JSON bundles) bypass regex highlighting
/// and render as a bounded plain-text span to prevent catastrophic backtracking.
pub const MAX_HIGHLIGHT_LINE_BYTES: usize = 2048;

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static THEME_SET: OnceLock<EmbeddedLazyThemeSet> = OnceLock::new();

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightSpan {
    pub text: String,
    pub fg_rgb: u32,
    pub bold: bool,
    pub italic: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightedDocument {
    pub language_name: String,
    pub lines: Vec<Vec<HighlightSpan>>,
    pub total_lines: usize,
}

fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(two_face::syntax::extra_newlines)
}

fn theme_for_mode(is_dark: bool) -> &'static Theme {
    let themes = THEME_SET.get_or_init(two_face::theme::extra);
    if is_dark {
        themes.get(EmbeddedThemeName::OneHalfDark)
    } else {
        themes.get(EmbeddedThemeName::OneHalfLight)
    }
}

/// Number of embedded language grammars bundled from `two-face` (`bat`).
pub fn supported_language_count() -> usize {
    syntax_set().syntaxes().len()
}

fn resolve_syntax(path: &Path, first_line: &str) -> &'static SyntaxReference {
    let ss = syntax_set();

    // 1. RenkuOS / Haiku & assembly file type aliases.
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        let alias = match lower.as_str() {
            "rdef" => Some("cpp"),
            "recipe" => Some("sh"),
            "s" => Some("asm"),
            _ => None,
        };
        if let Some(mapped) = alias
            && let Some(syn) = ss
                .find_syntax_by_extension(mapped)
                .or_else(|| ss.find_syntax_by_token(mapped))
        {
            return syn;
        }
    }

    // 2. Exact filename match (e.g. Dockerfile, Makefile, CMakeLists.txt, .gitignore).
    if let Some(file_name) = path.file_name().and_then(|n| n.to_str()) {
        if let Some(syn) = ss.find_syntax_by_extension(file_name) {
            return syn;
        }
        if file_name.eq_ignore_ascii_case("Jamfile")
            && let Some(syn) = ss.find_syntax_by_name("Makefile")
        {
            return syn;
        }
    }

    // 3. Extension match (exact, then lowercased).
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if let Some(syn) = ss.find_syntax_by_extension(ext) {
            return syn;
        }
        let lower = ext.to_ascii_lowercase();
        if let Some(syn) = ss.find_syntax_by_extension(&lower) {
            return syn;
        }
    }

    // 4. First-line / shebang detection (e.g. `#!/usr/bin/env python3`, `<?xml`).
    if !first_line.is_empty()
        && let Some(syn) = ss.find_syntax_by_first_line(first_line)
    {
        return syn;
    }

    ss.find_syntax_plain_text()
}

/// Returns `true` if `path` or `first_line` matches any known non-Plain-Text grammar.
pub fn is_known_code_file(path: &Path, first_line: &str) -> bool {
    resolve_syntax(path, first_line).name != "Plain Text"
}

fn color_to_rgb24(c: Color) -> u32 {
    (u32::from(c.r) << 16) | (u32::from(c.g) << 8) | u32::from(c.b)
}

fn default_fg_rgb(theme: &Theme, is_dark: bool) -> u32 {
    theme
        .settings
        .foreground
        .map(color_to_rgb24)
        .unwrap_or(if is_dark { 0xdcdfe4 } else { 0x1e1e1e })
}

fn normalize_display_text(piece: &str) -> String {
    let trimmed = piece.trim_end_matches(['\r', '\n']);
    if trimmed.contains('\t') {
        trimmed.replace('\t', "    ")
    } else {
        trimmed.to_string()
    }
}

/// Highlights a standalone code snippet (e.g. from a Markdown fenced block) using
/// a language tag such as `"rust"`, `"python"`, `"c++"`, or `"bash"`.
pub fn highlight_code_snippet(
    lang_hint: &str,
    content: &str,
    max_lines: usize,
    is_dark: bool,
) -> (String, Vec<Vec<HighlightSpan>>) {
    let ss = syntax_set();
    let token = lang_hint.split_whitespace().next().unwrap_or("").trim();
    let syntax = if token.is_empty() {
        ss.find_syntax_plain_text()
    } else {
        ss.find_syntax_by_token(token)
            .or_else(|| ss.find_syntax_by_extension(&token.to_ascii_lowercase()))
            .or_else(|| ss.find_syntax_by_name(token))
            .unwrap_or_else(|| ss.find_syntax_plain_text())
    };
    let highlighted = highlight_with_syntax(syntax, content, max_lines, is_dark, None);
    (highlighted.language_name, highlighted.lines)
}

/// Highlights up to `max_lines` of `content` with persistent multi-line grammar state.
pub fn highlight_document(
    path: &Path,
    content: &str,
    max_lines: usize,
    is_dark: bool,
) -> HighlightedDocument {
    let never = AtomicBool::new(false);
    highlight_document_cancellable(path, content, max_lines, is_dark, &never)
}

/// Cancellable variant of [`highlight_document`] that checks `cancel` on each
/// line so worker shutdown and rapid file stepping abort promptly.
pub fn highlight_document_cancellable(
    path: &Path,
    content: &str,
    max_lines: usize,
    is_dark: bool,
    cancel: &AtomicBool,
) -> HighlightedDocument {
    let first_line = content.lines().next().unwrap_or("");
    let syntax = resolve_syntax(path, first_line);
    highlight_with_syntax(syntax, content, max_lines, is_dark, Some(cancel))
}

fn highlight_with_syntax(
    syntax: &'static SyntaxReference,
    content: &str,
    max_lines: usize,
    is_dark: bool,
    cancel: Option<&AtomicBool>,
) -> HighlightedDocument {
    let ss = syntax_set();
    let theme = theme_for_mode(is_dark);
    let fallback_fg = default_fg_rgb(theme, is_dark);

    let mut highlighter = HighlightLines::new(syntax, theme);
    let mut lines = Vec::new();
    let mut total_lines = 0usize;

    for raw_line in LinesWithEndings::from(content) {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            break;
        }
        total_lines += 1;
        if lines.len() >= max_lines {
            continue;
        }
        let mut row_spans: Vec<HighlightSpan> = Vec::new();
        if raw_line.len() > MAX_HIGHLIGHT_LINE_BYTES {
            let cut = raw_line.floor_char_boundary(MAX_HIGHLIGHT_LINE_BYTES);
            let mut text = normalize_display_text(&raw_line[..cut]);
            text.push('…');
            row_spans.push(HighlightSpan {
                text,
                fg_rgb: fallback_fg,
                bold: false,
                italic: false,
            });
            lines.push(row_spans);
            continue;
        }
        match highlighter.highlight_line(raw_line, ss) {
            Ok(ranges) => {
                for (style, piece) in ranges {
                    let text = normalize_display_text(piece);
                    if text.is_empty() {
                        continue;
                    }
                    let fg_rgb = color_to_rgb24(style.foreground);
                    let bold = style.font_style.contains(FontStyle::BOLD);
                    let italic = style.font_style.contains(FontStyle::ITALIC);
                    if let Some(last) = row_spans.last_mut()
                        && last.fg_rgb == fg_rgb
                        && last.bold == bold
                        && last.italic == italic
                    {
                        last.text.push_str(&text);
                    } else {
                        row_spans.push(HighlightSpan {
                            text,
                            fg_rgb,
                            bold,
                            italic,
                        });
                    }
                }
            }
            Err(_) => {
                let text = normalize_display_text(raw_line);
                if !text.is_empty() {
                    row_spans.push(HighlightSpan {
                        text,
                        fg_rgb: fallback_fg,
                        bold: false,
                        italic: false,
                    });
                }
            }
        }
        lines.push(row_spans);
    }

    HighlightedDocument {
        language_name: syntax.name.clone(),
        lines,
        total_lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn rgb_luma(c: u32) -> u32 {
        let r = (c >> 16) & 0xFF;
        let g = (c >> 8) & 0xFF;
        let b = c & 0xFF;
        (r * 299 + g * 587 + b * 114) / 1000
    }

    #[test]
    fn loads_full_two_face_language_bundle() {
        assert!(
            supported_language_count() >= 100,
            "expected >= 100 syntaxes from two-face, got {}",
            supported_language_count()
        );
    }

    #[test]
    fn bypasses_regex_on_huge_minified_lines_and_respects_cancel() {
        let minified = format!("var a = \"{}\";\n", "x".repeat(65_536));
        let t0 = std::time::Instant::now();
        let doc = highlight_document(Path::new("bundle.min.js"), &minified, 100, false);
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(500),
            "minified single line must bypass fancy-regex promptly"
        );
        assert_eq!(doc.lines.len(), 1);
        assert!(doc.lines[0][0].text.ends_with('…'));

        let cancelled = AtomicBool::new(true);
        let aborted = highlight_document_cancellable(
            Path::new("main.rs"),
            "fn a() {}\nfn b() {}\n",
            100,
            false,
            &cancelled,
        );
        assert!(aborted.lines.is_empty());
    }

    #[test]
    fn highlights_rust_with_multiline_comment_state() {
        let src = "/* multi-line\n   block comment */\nfn answer() -> u32 {\n    let x = \"hello\";\n    42\n}\n";
        let doc = highlight_document(Path::new("demo.rs"), src, 100, false);
        assert_eq!(doc.language_name, "Rust");
        assert_eq!(doc.total_lines, 6);
        assert_eq!(doc.lines.len(), 6);

        // Multi-line comment state persists from line 0 onto line 1
        let line0_fg = doc.lines[0].first().expect("line 0 span").fg_rgb;
        let line1_fg = doc.lines[1].first().expect("line 1 span").fg_rgb;
        assert_eq!(line0_fg, line1_fg, "block comment color must persist across lines");

        // Rust code line has multiple distinct colors (keyword, ident, type, etc.)
        let colors: HashSet<u32> = doc.lines[2..5]
            .iter()
            .flat_map(|l| l.iter().map(|s| s.fg_rgb))
            .collect();
        assert!(colors.len() >= 3, "expected >= 3 syntax colors in Rust snippet, got {:?}", colors);
    }

    #[test]
    fn detects_diverse_languages_by_extension_filename_and_shebang() {
        let cases = [
            ("main.rs", "fn main() {}", "Rust"),
            ("bridge.cpp", "int main() { return 0; }", "C++"),
            ("app.ts", "const x: number = 1;", "TypeScript"),
            ("script.py", "def f(x): return x", "Python"),
            ("server.go", "package main", "Go"),
            ("Cargo.toml", "[package]\nname = \"a\"", "TOML"),
            ("data.json", "{\"ok\": true}", "JSON"),
            ("ci.yml", "name: CI", "YAML"),
            ("query.sql", "SELECT 1;", "SQL"),
            ("index.html", "<html></html>", "HTML"),
            ("style.css", "body { color: red; }", "CSS"),
            ("build.sh", "echo hi", "Bash"),
            ("README.md", "# Title", "Markdown"),
            ("Dockerfile", "FROM alpine:3.20", "Dockerfile"),
            ("Makefile", "all:\n\techo ok", "Makefile"),
            // RenkuOS / Haiku specific aliases
            ("App.rdef", "resource app_signature \"x\";", "C++"),
            ("rust_bin-1.99.0.recipe", "SUMMARY=\"Rust\"", "Bash"),
            // Extensionless shebang detection
            ("run_tool", "#!/usr/bin/env python3\nprint(1)", "Python"),
        ];
        for (name, sample, expected_substr) in cases {
            let first_line = sample.lines().next().unwrap_or("");
            assert!(
                is_known_code_file(Path::new(name), first_line),
                "expected {name} to be recognized as code"
            );
            let doc = highlight_document(Path::new(name), sample, 50, false);
            assert!(
                doc.language_name
                    .to_ascii_lowercase()
                    .contains(&expected_substr.to_ascii_lowercase()),
                "for {name}: expected language containing {expected_substr:?}, got {:?}",
                doc.language_name
            );
        }
    }

    #[test]
    fn highlights_all_desktop_code_sample_languages_including_assembly() {
        let samples = [
            ("01_rust.rs", "pub fn f() -> u32 { 42 }\n"),
            ("02_c.c", "#include <stdio.h>\nint main(void) { return 0; }\n"),
            ("03_cpp.cpp", "namespace r { template<class T> class C {}; }\n"),
            ("04_zig.zig", "const std = @import(\"std\");\npub fn main() void {}\n"),
            ("05_go.go", "package main\nfunc main() { println(1) }\n"),
            ("06_asm.s", ".global f\nf:\n    xorq %rax, %rax # zero\n    ret\n"),
            ("07_python.py", "def greet(x: str) -> str:\n    return f'hi {x}'\n"),
            ("08_typescript.ts", "export interface X { readonly id: number; }\n"),
            ("09_javascript.js", "export class A { constructor(x = 1) { this.x = x; } }\n"),
            ("10_java.java", "public final class A { int x = 42; }\n"),
            ("11_csharp.cs", "public record P(string Name, int Id);\n"),
            ("12_swift.swift", "enum Kind { case image(width: Int) }\n"),
            ("13_kotlin.kt", "data class Entry(val name: String, val size: Long)\n"),
            ("14_ruby.rb", "module Renku\n  def hi; puts 'ok'; end\nend\n"),
            ("15_php.php", "<?php\nfunction f(int $x): int { return $x + 1; }\n"),
            ("16_lua.lua", "local function add(a, b) return a + b end\n"),
            ("17_perl.pl", "use strict;\nmy $x = 'renku';\n"),
            ("18_haskell.hs", "module M where\nf :: Int -> Int\nf x = x + 1\n"),
            ("19_ocaml.ml", "let rec f x = if x = 0 then 1 else x\n"),
            ("20_elixir.ex", "defmodule M do\n  def hi(x), do: \"#{x}\"\nend\n"),
            ("21_scala.scala", "object Main { val x: Int = 42 }\n"),
            ("22_clojure.clj", "(defn add [a b] (+ a b))\n"),
            ("23_erlang.erl", "-module(m).\nf(X) when X > 0 -> ok.\n"),
            ("24_html.html", "<!DOCTYPE html><html><body><h1>Hi</h1></body></html>\n"),
            ("25_css.css", ":root { --bg: #d8d8d8; }\n.box { display: grid; }\n"),
            ("26_sql.sql", "SELECT COUNT(*) FROM files WHERE size > 0;\n"),
            ("27_graphql.graphql", "type File { path: String! size: Int! }\n"),
            ("28_xml.xml", "<?xml version=\"1.0\"?><pkg name=\"ql\" />\n"),
            ("30_bash.sh", "#!/usr/bin/env bash\nset -euo pipefail\necho \"$HOME\"\n"),
            ("31_json.json", "{\"name\": \"Renku\", \"ok\": true, \"n\": 1}\n"),
            ("32_yaml.yml", "name: CI\non: [push]\n"),
            ("33_toml.toml", "[package]\nname = \"ql\"\n"),
            ("34_ini.ini", "[window]\nwidth = 780\n"),
            ("Dockerfile", "FROM rust:1.86-slim\nRUN cargo build --release\n"),
            ("Makefile", "all:\n\tcargo test\n"),
            ("37_cmake.cmake", "cmake_minimum_required(VERSION 3.24)\nproject(QL)\n"),
            ("38_nix.nix", "{ pkgs }: pkgs.mkShell { name = \"dev\"; }\n"),
            ("39_patch.diff", "--- a/x.c\n+++ b/x.c\n@@ -1 +1 @@\n-old\n+new\n"),
            ("40_haiku_resource.rdef", "resource app_signature \"application/x-vnd.Renku\";\n"),
            ("41_renku_port.recipe", "SUMMARY=\"Quick Look\"\nREVISION=\"1\"\n"),
            ("42_shebang_script", "#!/usr/bin/env python3\ndef hi(): return 42\n"),
        ];
        for (file_name, src) in samples {
            let doc = highlight_document(Path::new(file_name), src, 50, false);
            assert_ne!(
                doc.language_name, "Plain Text",
                "{file_name} should resolve to a dedicated syntax grammar, not Plain Text"
            );
            let colors: HashSet<u32> = doc
                .lines
                .iter()
                .flat_map(|l| l.iter().map(|s| s.fg_rgb))
                .collect();
            assert!(
                colors.len() >= 2,
                "{file_name} ({}) should highlight with >= 2 colors, got {:?}",
                doc.language_name,
                colors
            );
        }
    }

    #[test]
    fn light_and_dark_themes_produce_contrasting_palettes() {
        let src = "pub fn greet(name: &str) -> String { format!(\"hi {name}\") }\n";
        let light = highlight_document(Path::new("greet.rs"), src, 50, false);
        let dark = highlight_document(Path::new("greet.rs"), src, 50, true);

        let avg_luma = |doc: &HighlightedDocument| -> u32 {
            let mut sum = 0u32;
            let mut n = 0u32;
            for span in &doc.lines[0] {
                if !span.text.trim().is_empty() {
                    sum += rgb_luma(span.fg_rgb);
                    n += 1;
                }
            }
            sum / n.max(1)
        };
        assert!(
            avg_luma(&dark) > avg_luma(&light) + 40,
            "dark theme text ({}) should be significantly brighter than light theme text ({})",
            avg_luma(&dark),
            avg_luma(&light)
        );
    }

    #[test]
    fn expands_tabs_strips_newlines_and_respects_max_lines_cap() {
        let src = "line0\r\n\tindented\nline2\nline3\nline4\n";
        let doc = highlight_document(Path::new("notes.txt"), src, 3, false);
        assert_eq!(doc.total_lines, 5);
        assert_eq!(doc.lines.len(), 3);
        let joined0: String = doc.lines[0].iter().map(|s| s.text.as_str()).collect();
        let joined1: String = doc.lines[1].iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined0, "line0");
        assert_eq!(joined1, "    indented");
    }

    #[test]
    fn markdown_fenced_code_block_highlights_embedded_code() {
        let md = "# Heading\n\n```rust\nlet x = 42;\n```\n";
        let doc = highlight_document(Path::new("doc.md"), md, 50, false);
        assert!(doc.language_name.contains("Markdown"));
        let code_colors: HashSet<u32> = doc.lines[3].iter().map(|s| s.fg_rgb).collect();
        assert!(
            code_colors.len() >= 2,
            "embedded Rust inside Markdown fence should highlight with >= 2 colors"
        );
    }
}
