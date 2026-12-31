//! A best-effort outline of common one-line declarations. Return identifiers
//! only, so signatures, constants and function bodies stay out of the map.

#[derive(Clone, Copy)]
pub(super) enum Language {
    Rust,
    Python,
    JavaScript,
    Go,
}

impl Language {
    pub fn from_extension(ext: &str) -> Option<Self> {
        Some(match ext {
            "rs" => Self::Rust,
            "py" | "pyi" => Self::Python,
            "js" | "mjs" | "cjs" | "jsx" | "ts" | "tsx" | "mts" | "cts" => Self::JavaScript,
            "go" => Self::Go,
            _ => return None,
        })
    }

    fn declaration(self, line: &str) -> Option<(&str, &str, bool)> {
        let (kind, rest, public) = match self {
            Self::Rust => {
                let public = line.starts_with("pub ") || line.starts_with("pub(");
                let line = if line.starts_with("pub(") { line.split_once(')')?.1.trim_start() } else { line };
                let line = line.strip_prefix("pub ").unwrap_or(line).trim_start();
                let line = line.strip_prefix("const ").filter(|tail| tail.starts_with("fn ")).unwrap_or(line);
                let (kind, rest) = keyword(line, &["async", "unsafe", "extern", "\"C\"", "default"])?;
                if !matches!(kind, "fn" | "struct" | "enum" | "trait" | "type" | "mod" | "const") {
                    return None;
                }
                (kind, rest, public)
            }
            Self::Python => {
                let (kind, rest) = keyword(line, &["async"])?;
                if !matches!(kind, "def" | "class") {
                    return None;
                }
                (kind, rest, !rest.starts_with('_'))
            }
            Self::JavaScript => {
                let (kind, rest) = keyword(line, &["export", "default", "declare", "abstract", "async"])?;
                if !matches!(kind, "function" | "class" | "interface" | "enum" | "type" | "const") {
                    return None;
                }
                (kind, rest, line.starts_with("export "))
            }
            Self::Go => {
                let (kind, mut rest) = keyword(line, &[])?;
                if !matches!(kind, "func" | "type") {
                    return None;
                }
                if rest.starts_with('(') {
                    rest = rest.split_once(')')?.1.trim_start();
                }
                (kind, rest, rest.starts_with(char::is_uppercase))
            }
        };
        let name = rest.split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '$')).next()?;
        (!name.is_empty() && name.len() <= 120).then_some((kind, name, public))
    }
}

fn keyword<'a>(mut line: &'a str, modifiers: &[&str]) -> Option<(&'a str, &'a str)> {
    loop {
        let (word, rest) = line.split_once(char::is_whitespace)?;
        line = rest.trim_start();
        if !modifiers.contains(&word) {
            return Some((word, line));
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Match {
    Exact,
    Partial,
    Other,
}

pub(super) fn outline(language: Language, source: &str, query: &str) -> (Match, String) {
    let mut found = Vec::new();
    let mut in_comment = false;
    for (index, line) in source.lines().enumerate() {
        let indented = line.starts_with(char::is_whitespace);
        let line = line.trim_start();
        if in_comment || line.starts_with("/*") {
            in_comment = !line.contains("*/");
            continue;
        }
        if let Some((kind, name, public)) = language.declaration(line) {
            if matches!(language, Language::JavaScript) && kind == "const" && indented && !public {
                continue;
            }
            let lower = name.to_lowercase();
            let rank = if query.is_empty() {
                Match::Other
            } else if lower == query {
                Match::Exact
            } else if lower.contains(query) {
                Match::Partial
            } else {
                Match::Other
            };
            let priority = match (kind, name) {
                ("fn" | "def" | "func" | "function", "main") => 0,
                ("mod" | "const", _) => 3,
                _ if public => 1,
                _ => 2,
            };
            found.push((rank, priority, index + 1, kind, name));
        }
    }
    found.sort_unstable();
    let best = found.first().map_or(Match::Other, |item| item.0);
    found.truncate(8);
    // Select the most useful declarations, then show them in source order.
    found.sort_unstable_by_key(|item| item.2);
    let mut lines = String::new();
    for (rank, _, number, kind, name) in found {
        if best != Match::Other && rank == Match::Other {
            continue;
        }
        lines.push_str(&format!("\n  {number}: {kind} {name}"));
    }
    (best, lines)
}
