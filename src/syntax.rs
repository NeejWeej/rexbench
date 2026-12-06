//! Ultra-fast, zero-dependency syntax highlighter covering 20+ languages.

use std::path::Path;

use crate::theme::{Style, Theme};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Rust,
    Python,
    JsTs,
    Go,
    Zig,
    JavaKotlin,
    CCpp,
    Lua,
    Shell,
    Json,
    Yaml,
    Toml,
    Markdown,
    HtmlXml,
    Css,
    Sql,
    Diff,
    Plain,
}

impl Lang {
    pub fn from_path(path: &Path) -> Self {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if matches!(name.as_str(), "makefile" | "gnumakefile" | "dockerfile" | "containerfile")
            || name.starts_with("dockerfile.")
        {
            return Self::Shell;
        }
        if matches!(name.as_str(), "build" | "workspace" | "build.bazel" | "module.bazel") {
            return Self::Python;
        }
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        Self::from_name(&ext)
    }

    pub fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "rs" | "rust" => Self::Rust,
            "py" | "pyi" | "python" | "star" | "bzl" => Self::Python,
            "js" | "jsx" | "ts" | "tsx" | "mjs" | "cjs" | "javascript" | "typescript" => Self::JsTs,
            "go" | "golang" => Self::Go,
            "zig" => Self::Zig,
            "java" | "kt" | "kts" | "kotlin" => Self::JavaKotlin,
            "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "c++" => Self::CCpp,
            "lua" => Self::Lua,
            "sh" | "bash" | "zsh" | "fish" | "shell" | "dockerfile" => Self::Shell,
            "json" | "jsonl" | "jsonc" => Self::Json,
            "yml" | "yaml" => Self::Yaml,
            "toml" | "ini" | "conf" | "cfg" => Self::Toml,
            "md" | "markdown" | "mdx" => Self::Markdown,
            "html" | "htm" | "xml" | "svg" => Self::HtmlXml,
            "css" | "scss" | "sass" => Self::Css,
            "sql" => Self::Sql,
            "diff" | "patch" => Self::Diff,
            _ => Self::Plain,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Rust => "Rust",
            Self::Python => "Python",
            Self::JsTs => "JS/TS",
            Self::Go => "Go",
            Self::Zig => "Zig",
            Self::JavaKotlin => "Java/Kotlin",
            Self::CCpp => "C/C++",
            Self::Lua => "Lua",
            Self::Shell => "Shell",
            Self::Json => "JSON",
            Self::Yaml => "YAML",
            Self::Toml => "TOML",
            Self::Markdown => "Markdown",
            Self::HtmlXml => "HTML/XML",
            Self::Css => "CSS",
            Self::Sql => "SQL",
            Self::Diff => "Diff",
            Self::Plain => "Plain",
        }
    }

    pub fn comment_prefix(self) -> &'static str {
        match self {
            Self::Python | Self::Shell | Self::Yaml | Self::Toml => "# ",
            Self::Lua | Self::Sql => "-- ",
            Self::HtmlXml => "<!-- ",
            Self::Css => "/* ",
            _ => "// ",
        }
    }

    pub fn uses_colon_indent(self) -> bool {
        matches!(self, Self::Python | Self::Yaml)
    }

    fn line_comment(self) -> Option<&'static str> {
        match self {
            Self::Rust | Self::JsTs | Self::Go | Self::Zig | Self::JavaKotlin | Self::CCpp => Some("//"),
            Self::Python | Self::Shell | Self::Yaml | Self::Toml => Some("#"),
            Self::Lua | Self::Sql => Some("--"),
            _ => None,
        }
    }

    fn keywords(self) -> &'static [&'static str] {
        match self {
            Self::Rust => &[
                "fn", "let", "mut", "pub", "struct", "enum", "impl", "trait", "for", "while",
                "loop", "if", "else", "match", "return", "use", "mod", "crate", "super", "self",
                "Self", "where", "type", "const", "static", "async", "await", "move", "ref",
                "in", "as", "break", "continue", "unsafe", "extern", "dyn", "true", "false",
            ],
            Self::Python => &[
                "def", "class", "if", "elif", "else", "for", "while", "try", "except", "finally",
                "with", "as", "import", "from", "return", "yield", "pass", "break", "continue",
                "lambda", "and", "or", "not", "in", "is", "None", "True", "False", "async",
                "await", "raise", "assert", "del", "global", "nonlocal", "match", "case", "self",
            ],
            Self::JsTs => &[
                "function", "const", "let", "var", "if", "else", "for", "while", "do", "switch",
                "case", "default", "break", "continue", "return", "try", "catch", "finally",
                "throw", "new", "class", "extends", "implements", "interface", "type", "enum",
                "import", "export", "from", "as", "async", "await", "yield", "this", "super",
                "typeof", "instanceof", "in", "of", "true", "false", "null", "undefined", "void",
            ],
            Self::Go => &[
                "func", "var", "const", "type", "struct", "interface", "map", "chan", "package",
                "import", "if", "else", "for", "range", "switch", "case", "default", "select",
                "go", "defer", "return", "break", "continue", "fallthrough", "true", "false", "nil",
            ],
            Self::Zig => &[
                "fn", "const", "var", "pub", "struct", "enum", "union", "error", "if", "else",
                "while", "for", "switch", "return", "break", "continue", "defer", "errdefer",
                "try", "catch", "orelse", "and", "or", "comptime", "inline", "test", "true", "false", "null",
            ],
            Self::JavaKotlin => &[
                "class", "interface", "enum", "object", "fun", "val", "var", "public", "private",
                "protected", "static", "final", "abstract", "override", "sealed", "data", "if",
                "else", "when", "switch", "case", "for", "while", "do", "try", "catch", "finally",
                "throw", "return", "import", "package", "new", "this", "super", "extends",
                "implements", "void", "true", "false", "null", "suspend", "companion", "in", "is",
            ],
            Self::CCpp => &[
                "int", "char", "void", "bool", "float", "double", "long", "short", "unsigned",
                "signed", "const", "static", "extern", "struct", "union", "enum", "typedef",
                "class", "namespace", "template", "typename", "public", "private", "protected",
                "virtual", "override", "if", "else", "for", "while", "do", "switch", "case",
                "default", "break", "continue", "return", "sizeof", "auto", "nullptr", "true", "false",
            ],
            Self::Lua => &[
                "local", "function", "end", "if", "then", "elseif", "else", "for", "in", "while",
                "do", "repeat", "until", "return", "break", "and", "or", "not", "true", "false", "nil",
            ],
            Self::Shell => &[
                "if", "then", "else", "elif", "fi", "for", "in", "do", "done", "while", "until",
                "case", "esac", "function", "local", "export", "return", "exit", "exec", "set",
                "unset", "shift", "readonly", "true", "false", "FROM", "RUN", "COPY", "WORKDIR", "ENV", "CMD",
            ],
            Self::Sql => &[
                "SELECT", "FROM", "WHERE", "JOIN", "LEFT", "RIGHT", "INNER", "OUTER", "ON", "AS",
                "GROUP", "BY", "ORDER", "HAVING", "LIMIT", "OFFSET", "INSERT", "INTO", "VALUES",
                "UPDATE", "SET", "DELETE", "CREATE", "TABLE", "INDEX", "DROP", "ALTER", "AND",
                "OR", "NOT", "NULL", "IS", "IN", "DISTINCT", "COUNT", "CASE", "WHEN", "THEN", "END",
                "select", "from", "where", "join", "on", "as", "group", "by", "order", "limit",
                "insert", "into", "values", "update", "set", "delete", "create", "table", "and", "or", "not", "null",
            ],
            _ => &[],
        }
    }
}

#[derive(Debug, Clone)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

/// Highlight one line of source code into styled spans.
pub fn highlight_line(line: &str, lang: Lang, theme: &Theme) -> Vec<Span> {
    if line.is_empty() {
        return Vec::new();
    }
    match lang {
        Lang::Plain => vec![Span {
            text: line.to_string(),
            style: Style::new().fg(theme.fg),
        }],
        Lang::Diff => highlight_diff_line(line, theme),
        Lang::Json => highlight_json_line(line, theme),
        Lang::Yaml | Lang::Toml => highlight_kv_line(line, lang, theme),
        Lang::Markdown => highlight_md_source_line(line, theme),
        Lang::HtmlXml => highlight_html_line(line, theme),
        _ => highlight_code_line(line, lang, theme),
    }
}

fn highlight_diff_line(line: &str, theme: &Theme) -> Vec<Span> {
    let style = if line.starts_with("+++") || line.starts_with("---") || line.starts_with("diff ") {
        Style::new().fg(theme.heading_fg).bold()
    } else if line.starts_with("@@") {
        Style::new().fg(theme.hunk_fg).bg(theme.hunk_bg).bold()
    } else if line.starts_with('+') {
        Style::new().fg(theme.git_added).bg(theme.add_bg)
    } else if line.starts_with('-') {
        Style::new().fg(theme.git_untracked).bg(theme.del_bg)
    } else {
        Style::new().fg(theme.fg)
    };
    vec![Span {
        text: line.to_string(),
        style,
    }]
}

fn highlight_md_source_line(line: &str, theme: &Theme) -> Vec<Span> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') {
        return vec![Span {
            text: line.to_string(),
            style: Style::new().fg(theme.syn_func).bold(),
        }];
    }
    if trimmed.starts_with("```") {
        return vec![Span {
            text: line.to_string(),
            style: Style::new().fg(theme.syn_string),
        }];
    }
    if trimmed.starts_with('>') {
        return vec![Span {
            text: line.to_string(),
            style: Style::new().fg(theme.syn_comment).italic(),
        }];
    }
    vec![Span {
        text: line.to_string(),
        style: Style::new().fg(theme.fg),
    }]
}

fn highlight_json_line(line: &str, theme: &Theme) -> Vec<Span> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            let rest = line[i..].trim_start();
            let style = if rest.starts_with(':') {
                Style::new().fg(theme.syn_func)
            } else {
                Style::new().fg(theme.syn_string)
            };
            out.push(Span {
                text: line[start..i].to_string(),
                style,
            });
        } else if b.is_ascii_digit() || (b == b'-' && bytes.get(i + 1).is_some_and(|c| c.is_ascii_digit())) {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_digit() || matches!(bytes[i], b'.' | b'e' | b'E' | b'+' | b'-'))
            {
                i += 1;
            }
            out.push(Span {
                text: line[start..i].to_string(),
                style: Style::new().fg(theme.syn_number),
            });
        } else if b.is_ascii_alphabetic() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let w = &line[start..i];
            let style = if matches!(w, "true" | "false" | "null") {
                Style::new().fg(theme.syn_keyword)
            } else {
                Style::new().fg(theme.fg)
            };
            out.push(Span {
                text: w.to_string(),
                style,
            });
        } else {
            let ch = line[i..].chars().next().unwrap();
            let end = i + ch.len_utf8();
            push_span(&mut out, &line[i..end], Style::new().fg(theme.fg));
            i = end;
        }
    }
    out
}

fn highlight_kv_line(line: &str, lang: Lang, theme: &Theme) -> Vec<Span> {
    let trimmed = line.trim_start();
    if trimmed.starts_with('#') {
        return vec![Span {
            text: line.to_string(),
            style: Style::new().fg(theme.syn_comment).italic(),
        }];
    }
    if lang == Lang::Toml && trimmed.starts_with('[') {
        return vec![Span {
            text: line.to_string(),
            style: Style::new().fg(theme.syn_attr).bold(),
        }];
    }
    let sep = if lang == Lang::Toml { '=' } else { ':' };
    if let Some(pos) = line.find(sep) {
        let key = &line[..pos];
        if !key.trim().is_empty() && !key.contains('"') {
            let mut out = vec![
                Span {
                    text: key.to_string(),
                    style: Style::new().fg(theme.syn_func),
                },
                Span {
                    text: line[pos..pos + 1].to_string(),
                    style: Style::new().fg(theme.dim_fg),
                },
            ];
            out.extend(highlight_code_line(&line[pos + 1..], lang, theme));
            return out;
        }
    }
    highlight_code_line(line, lang, theme)
}

fn highlight_html_line(line: &str, theme: &Theme) -> Vec<Span> {
    let mut out = Vec::new();
    let mut i = 0;
    let bytes = line.as_bytes();
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let start = i;
            if let Some(rel_end) = line[i..].find('>') {
                let end = i + rel_end + 1;
                let tag = &line[start..end];
                let style = if tag.starts_with("<!--") {
                    Style::new().fg(theme.syn_comment).italic()
                } else {
                    Style::new().fg(theme.syn_tag)
                };
                out.push(Span {
                    text: tag.to_string(),
                    style,
                });
                i = end;
                continue;
            }
        }
        let ch = line[i..].chars().next().unwrap();
        let end = i + ch.len_utf8();
        push_span(&mut out, &line[i..end], Style::new().fg(theme.fg));
        i = end;
    }
    out
}

fn highlight_code_line(line: &str, lang: Lang, theme: &Theme) -> Vec<Span> {
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let len = bytes.len();
    let comment = lang.line_comment();
    let keywords = lang.keywords();
    let mut i = 0;

    while i < len {
        // Line comment
        if let Some(c) = comment {
            if line[i..].starts_with(c) {
                out.push(Span {
                    text: line[i..].to_string(),
                    style: Style::new().fg(theme.syn_comment).italic(),
                });
                break;
            }
        }
        // Block comment on single line /* ... */
        if line[i..].starts_with("/*") {
            let end = line[i + 2..]
                .find("*/")
                .map(|p| i + 2 + p + 2)
                .unwrap_or(len);
            out.push(Span {
                text: line[i..end].to_string(),
                style: Style::new().fg(theme.syn_comment).italic(),
            });
            i = end;
            continue;
        }
        // Rust attribute / Python decorator / C preprocessor
        if (bytes[i] == b'@' && matches!(lang, Lang::Python | Lang::JavaKotlin | Lang::JsTs))
            || (lang == Lang::Rust && line[i..].starts_with("#["))
            || (lang == Lang::CCpp && bytes[i] == b'#' && line[..i].trim().is_empty())
        {
            let start = i;
            if lang == Lang::Rust {
                i = line[i..].find(']').map(|p| i + p + 1).unwrap_or(len);
            } else {
                i += 1;
                while i < len && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.')) {
                    i += 1;
                }
            }
            out.push(Span {
                text: line[start..i].to_string(),
                style: Style::new().fg(theme.syn_attr),
            });
            continue;
        }
        // Strings (", ', `)
        if matches!(bytes[i], b'"' | b'\'' | b'`') {
            // Avoid treating Rust lifetimes like `'a` as unclosed strings
            if lang == Lang::Rust && bytes[i] == b'\'' {
                let rest = &line[i + 1..];
                let is_char_lit = rest.starts_with('\\')
                    || rest.chars().nth(1) == Some('\'');
                if !is_char_lit {
                    let start = i;
                    i += 1;
                    while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                        i += 1;
                    }
                    out.push(Span {
                        text: line[start..i].to_string(),
                        style: Style::new().fg(theme.syn_const),
                    });
                    continue;
                }
            }
            let quote = bytes[i];
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && quote != b'`' && i + 1 < len {
                    i += 2;
                } else if bytes[i] == quote {
                    i += 1;
                    break;
                } else {
                    i += 1;
                }
            }
            out.push(Span {
                text: line[start..i].to_string(),
                style: Style::new().fg(theme.syn_string),
            });
            continue;
        }
        // Numbers
        if bytes[i].is_ascii_digit() {
            let start = i;
            i += 1;
            while i < len
                && (bytes[i].is_ascii_hexdigit()
                    || matches!(bytes[i], b'.' | b'_' | b'x' | b'X' | b'b' | b'o' | b'e' | b'E'))
            {
                i += 1;
            }
            out.push(Span {
                text: line[start..i].to_string(),
                style: Style::new().fg(theme.syn_number),
            });
            continue;
        }
        // Identifiers / keywords / functions / types
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &line[start..i];
            let next_byte = bytes.get(i).copied();
            let style = if keywords.contains(&word) {
                Style::new().fg(theme.syn_keyword)
            } else if lang == Lang::Rust && next_byte == Some(b'!') {
                i += 1;
                Style::new().fg(theme.syn_macro)
            } else if next_byte == Some(b'(') {
                Style::new().fg(theme.syn_func)
            } else if word.len() > 1 && word.bytes().all(|c| c.is_ascii_uppercase() || c == b'_' || c.is_ascii_digit()) {
                Style::new().fg(theme.syn_const)
            } else if word.as_bytes()[0].is_ascii_uppercase() {
                Style::new().fg(theme.syn_type)
            } else {
                Style::new().fg(theme.fg)
            };
            out.push(Span {
                text: line[start..i].to_string(),
                style,
            });
            continue;
        }

        let ch = line[i..].chars().next().unwrap();
        let end = i + ch.len_utf8();
        push_span(&mut out, &line[i..end], Style::new().fg(theme.fg));
        i = end;
    }

    out
}

fn push_span(out: &mut Vec<Span>, text: &str, style: Style) {
    if let Some(last) = out.last_mut() {
        if last.style == style {
            last.text.push_str(text);
            return;
        }
    }
    out.push(Span {
        text: text.to_string(),
        style,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rust_highlighting() {
        let theme = Theme::from_terminal(None, None, Some(false));
        let spans = highlight_line("pub fn hello(x: u32) -> String { println!(\"hi\"); // ok", Lang::Rust, &theme);
        assert!(spans.iter().any(|s| s.text == "fn" && s.style.fg == Some(theme.syn_keyword)));
        assert!(spans.iter().any(|s| s.text == "hello" && s.style.fg == Some(theme.syn_func)));
        assert!(spans.iter().any(|s| s.text == "println!" && s.style.fg == Some(theme.syn_macro)));
        assert!(spans.iter().any(|s| s.text == "\"hi\"" && s.style.fg == Some(theme.syn_string)));
        assert!(spans.iter().any(|s| s.text == "// ok" && s.style.fg == Some(theme.syn_comment)));
    }
}
