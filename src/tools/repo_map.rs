//! A bounded, on-demand map of a local project. No index or background scan.
mod symbols;

use std::{fs, path::Path};

use anyhow::ensure;
use ignore::WalkBuilder;
use serde_json::{Value, json};

use self::symbols::{Language, Match, outline};
use super::tool::{AgentTool, OUTPUT_CHAR_CAP, ToolContext, ToolOutcome, ToolPlan, resolve_path, str_arg};
use crate::{Action, Cancel, util::cut};

const MAX_ENTRIES: usize = 20_000;
const MAX_SOURCE: u64 = 256 * 1024;
const SCAN_BYTES: u64 = 16 * 1024 * 1024;
const MAX_FILES: usize = 32;

pub(super) struct RepoMap;

impl AgentTool for RepoMap {
    fn parallel_read(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "repo_map"
    }

    fn description(&self) -> &str {
        "List important files and likely definitions with line numbers in this project. Supports Rust, Python, JS/TS and Go. Use search for references."
    }

    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{
            "query":{"type":"string","description":"Optional case-insensitive part of a relative path or symbol name."}
        }, "additionalProperties":false})
    }

    fn describe(&self, args: &Value, workspace: &Path) -> ToolPlan {
        let root = resolve_path(".", workspace);
        let query = cut(str_arg(args, "query").trim(), 100);
        ToolPlan {
            summary: format!("Map project {query}").trim_end().into(),
            detail: root.display().to_string(),
            action: Action::Read(vec![root]),
        }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext<'_>) -> ToolOutcome {
        let root = resolve_path(".", ctx.workspace);
        match repository_map(&root, str_arg(args, "query"), ctx.cancel) {
            Ok(output) => ToolOutcome { output, failed: false },
            Err(error) => ToolOutcome::failed(error.to_string()),
        }
    }
}

fn priority(path: &Path, name: &str, source: bool) -> Option<u8> {
    let root = path.components().count() == 1;
    let auxiliary =
        path.iter().any(|part| matches!(part.to_str(), Some("examples" | "tests" | "fixtures" | "benches")));
    if matches!(name, "cargo.toml" | "package.json" | "pyproject.toml" | "go.mod" | "readme.md" | "makefile") {
        return Some(if root {
            0
        } else if auxiliary {
            6
        } else {
            3
        });
    }
    if !source || name.ends_with(".min.js") {
        return None;
    }
    if auxiliary {
        return Some(6);
    }
    Some(match name {
        "main.rs" | "main.py" | "__main__.py" | "main.go" | "index.ts" | "index.js" | "main.ts" | "main.tsx" => 1,
        "lib.rs" | "index.tsx" | "index.jsx" | "__init__.py" => 2,
        "mod.rs" => 4,
        "tests.rs" | "test.py" => 6,
        _ => 5,
    })
}

struct Candidate {
    path: String,
    entry: ignore::DirEntry,
    language: Option<Language>,
    path_match: bool,
    order: u8,
}

/// List important relative files and one-based definition lines. A nonempty
/// query matches a path or declaration name, ignoring case. Rebuild on each
/// call so edits and ignore rules take effect immediately.
pub fn repository_map(root: &Path, query: &str, cancel: &Cancel) -> anyhow::Result<String> {
    ensure!(root.is_dir(), "Not a directory: {}", root.display());
    let query = query.trim().replace('\\', "/").to_lowercase();
    let walk = WalkBuilder::new(root)
        .parents(false)
        .git_global(false)
        .require_git(false)
        .sort_by_file_name(Ord::cmp)
        .filter_entry(|entry| {
            entry.depth() == 0
                || !matches!(
                    entry.file_name().to_str(),
                    Some("target" | "node_modules" | "vendor" | "dist" | "build" | "__pycache__" | "venv")
                )
        })
        .build();
    let mut candidates = Vec::new();
    let mut limited = false;
    let mut skipped = 0;
    for (i, item) in walk.enumerate() {
        ensure!(!cancel.is_cancelled(), "Stopped");
        if i >= MAX_ENTRIES {
            limited = true;
            break;
        }
        let Ok(entry) = item else {
            skipped += 1;
            continue;
        };
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.path().strip_prefix(root)?;
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        let language = name.rsplit_once('.').and_then(|(_, ext)| Language::from_extension(ext));
        let Some(order) = priority(path, &name, language.is_some()) else { continue };
        let relative = path.to_string_lossy().replace('\\', "/").replace(char::is_control, " ");
        let path_match = relative.to_lowercase().contains(&query);
        if path_match || language.is_some() {
            candidates.push(Candidate { path: relative, entry, language, path_match, order });
        }
    }
    // Prefer entry points and matching paths even if the read budget runs out.
    candidates.sort_unstable_by(|a, b| {
        let key = |file: &Candidate| (!file.path_match, file.order, file.entry.depth());
        key(a).cmp(&key(b)).then_with(|| a.path.cmp(&b.path))
    });
    let mut remaining = SCAN_BYTES;
    let mut results = Vec::new();
    for Candidate { path, entry, language, path_match, order } in candidates {
        ensure!(!cancel.is_cancelled(), "Stopped");
        // With no query the scan order is already the final display order.
        if query.is_empty() && results.len() == MAX_FILES {
            limited = true;
            break;
        }
        let mut rank = Match::Other;
        let mut lines = String::new();
        if let Some(language) = language {
            let Ok(metadata) = entry.metadata() else {
                skipped += 1;
                continue;
            };
            if metadata.len() > MAX_SOURCE {
                skipped += 1;
                continue;
            }
            if metadata.len() > remaining {
                limited = true;
                continue;
            }
            remaining -= metadata.len();
            let Ok(text) = fs::read_to_string(entry.path()) else {
                skipped += 1;
                continue;
            };
            if text.contains('\0') {
                skipped += 1;
                continue;
            }
            (rank, lines) = outline(language, &text, &query);
        }
        if path_match || rank != Match::Other {
            results.push((rank, order, entry.depth(), path, lines));
        }
    }
    results.sort_unstable();
    let mut out = String::new();
    for (i, (_, _, _, path, lines)) in results.into_iter().enumerate() {
        if i == MAX_FILES || out.len() + path.len() + lines.len() + 1 > OUTPUT_CHAR_CAP - 160 {
            limited = true;
            break;
        }
        out.push_str(&path);
        out.push_str(&lines);
        out.push('\n');
    }
    if out.is_empty() {
        out.push_str("No matching project files or symbols.\n");
    }
    if limited {
        out.push_str("[Partial map. Narrow the query or use search.]\n");
    }
    if skipped > 0 {
        out.push_str(&format!("[Skipped {skipped} unreadable, binary or large entries.]\n"));
    }
    Ok(out.trim_end().into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_entry_points_and_exact_definition_matches() {
        let root = crate::test_temp::path("repo-map");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("Cargo.toml"), "private manifest content").unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}\npub fn start_server() {}").unwrap();
        fs::write(
            root.join("src/app.rs"),
            concat!(
                "/*\nfn fake() {}\n*/\n",
                "pub(crate) struct App;\n",
                "impl App {\n    pub async fn start(&self) {}\n}\n",
            ),
        )
        .unwrap();
        fs::write(root.join("start.py"), "class Config:\n    async def start_worker(self): pass").unwrap();
        fs::write(root.join("client.ts"), "export interface Client {}\nexport const startUI = () => 'private';")
            .unwrap();
        fs::write(root.join("server.go"), "type Service struct{}\nfunc (s *Service) Serve() {}").unwrap();
        let map = |q| repository_map(&root, q, &Cancel::new()).unwrap();
        let all = map("");
        assert!(all.starts_with("Cargo.toml\nsrc/main.rs\n"), "{all}");
        assert!(all.contains("4: struct App") && all.contains("1: interface Client") && all.contains("2: func Serve"));
        assert!(!all.contains("private") && !all.contains("fake"));
        let hits = map("START");
        assert!(hits.starts_with("src/app.rs\n  6: fn start\n"), "{hits}");
        assert!(hits.contains("2: def start_worker") && hits.contains("2: const startUI"));
        assert!(!hits.contains("struct App") && !hits.contains("server.go"));
        assert_eq!(map(r"src\app"), "src/app.rs\n  4: struct App\n  6: fn start");
        fs::write(root.join("src/app.rs"), "pub struct Changed;").unwrap();
        assert_eq!(map("changed"), "src/app.rs\n  1: struct Changed");
        assert!(map("missing").starts_with("No matching"));
    }

    #[test]
    fn real_entry_points_survive_long_module_lists_and_examples() {
        let root = crate::test_temp::path("repo-map-entry");
        fs::create_dir_all(root.join("examples")).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        let modules = (0..12).map(|n| format!("mod part{n};\n")).collect::<String>();
        fs::write(root.join("src/main.rs"), format!("{modules}fn main() {{}}")).unwrap();
        fs::write(root.join("src/lib.rs"), "pub struct Service;").unwrap();
        fs::write(root.join("examples/index.ts"), "function run() {\n  const local = 1;\n}").unwrap();
        let output = repository_map(&root, "", &Cancel::new()).unwrap();
        assert!(output.contains("13: fn main\nsrc/lib.rs"), "{output}");
        assert!(output.ends_with("examples/index.ts\n  1: function run"));
        assert!(repository_map(&root, "run", &Cancel::new()).unwrap().contains("examples/index.ts"));
    }

    #[test]
    fn respects_ignores_and_skips_unusable_sources() {
        let root = crate::test_temp::path("repo-map-skip");
        for dir in ["target", "vendor", "node_modules", "dist", ".hidden", "src"] {
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("skip.rs"), "pub fn unwanted() {}").unwrap();
        }
        fs::write(root.join(".gitignore"), "src/skip.rs\n").unwrap();
        fs::write(root.join("src/main.rs"), "fn main() {}").unwrap();
        fs::write(root.join("invalid.rs"), b"fn unwanted() {}\0").unwrap();
        fs::write(root.join("too_big.rs"), vec![b'x'; MAX_SOURCE as usize + 1]).unwrap();
        fs::write(root.join("keys.env"), "SECRET=unwanted").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("src/main.rs"), root.join("link.rs")).unwrap();

        let output = repository_map(&root, "", &Cancel::new()).unwrap();
        assert_eq!(output, "src/main.rs\n  1: fn main\n[Skipped 2 unreadable, binary or large entries.]");
    }

    #[test]
    fn result_is_bounded_and_cancellable() {
        let root = crate::test_temp::path("repo-map-limit");
        fs::create_dir_all(&root).unwrap();
        for i in 0..=MAX_FILES {
            fs::write(root.join(format!("{i}.rs")), format!("pub fn file{i}() {{}}")).unwrap();
        }
        let cancel = Cancel::new();
        let first = repository_map(&root, "", &cancel).unwrap();
        assert!(first.contains("Partial map") && first.len() <= OUTPUT_CHAR_CAP);
        assert_eq!(first, repository_map(&root, "", &cancel).unwrap());
        cancel.cancel();
        assert!(repository_map(&root, "", &cancel).is_err());
    }
}
