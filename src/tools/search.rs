//! Bounded, read-only project navigation without a command interpreter.
#[cfg(test)]
use std::fs;
use std::path::Path;

use globset::Glob;
use ignore::WalkBuilder;
use serde_json::{Value, json};

use super::tool::{AgentTool, OUTPUT_CHAR_CAP, ToolContext, ToolOutcome, ToolPlan, resolve_path, str_arg};
use crate::{
    Action,
    util::{cut, short_path},
};

pub(super) enum Browse {
    List,
    Search,
}

impl AgentTool for Browse {
    fn parallel_read(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        match self {
            Self::List => "list",
            Self::Search => "search",
        }
    }

    fn description(&self) -> &str {
        match self {
            Self::List => "List immediate files and folders. Hidden and ignored entries are skipped.",
            Self::Search => {
                "Find files recursively by glob, or literal text / regex in UTF-8 files with line numbers. Skips hidden, ignored and large files, and the text of key and credential files."
            }
        }
    }

    fn parameters(&self) -> Value {
        let mut fields = json!({
            "path": {"type":"string", "description":"Directory, defaults to the working directory."},
            "limit": {"type":"integer","minimum":1,"maximum":200,"default":50}
        });
        if matches!(self, Self::Search) {
            fields["glob"] =
                json!({"type":"string", "description":"File pattern relative to path, e.g. *.rs or src/**/*.rs."});
            fields["query"] = json!({"type":"string","description":"Literal by default. Omit to list matching files."});
            fields["regex"] =
                json!({"type":"boolean","default":false,"description":"Use a Rust regular expression per line."});
            fields["ignore_case"] = json!({"type":"boolean","default":false});
            fields["context"] =
                json!({"type":"integer","minimum":0,"maximum":20,"description":"Lines before and after a match."});
        }
        json!({"type":"object","properties":fields})
    }

    fn describe(&self, args: &Value, workspace: &Path) -> ToolPlan {
        let path = resolve_path(str_arg(args, "path"), workspace);
        let short = short_path(&path.to_string_lossy(), Some(workspace));
        let summary = match self {
            Self::List => format!("List {short}"),
            Self::Search => {
                format!("Search {short} {}", cut(&format!("{} {}", str_arg(args, "glob"), str_arg(args, "query")), 100))
            }
        };
        ToolPlan {
            summary: summary.trim_end().into(),
            detail: path.display().to_string(),
            action: Action::Read(vec![path]),
        }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext<'_>) -> ToolOutcome {
        match self.browse(args, ctx) {
            Ok(output) => ToolOutcome { output, failed: false },
            Err(e) => ToolOutcome::failed(e.to_string()),
        }
    }
}

impl Browse {
    fn browse(&self, args: &Value, ctx: &ToolContext<'_>) -> anyhow::Result<String> {
        let root = resolve_path(str_arg(args, "path"), ctx.workspace);
        anyhow::ensure!(root.is_dir(), "Not a directory: {}", root.display());
        let list = matches!(self, Self::List);
        let query = str_arg(args, "query");
        let context = args["context"].as_u64().unwrap_or(0).min(20) as usize;
        let ignore_case = args["ignore_case"] == true;
        let re = if !list && !query.is_empty() && (args["regex"] == true || ignore_case) {
            let pattern = if args["regex"] == true { query.into() } else { regex::escape(query) };
            Some(regex::RegexBuilder::new(&pattern).case_insensitive(ignore_case).size_limit(2 * 1024 * 1024).build()?)
        } else {
            None
        };
        let matches = |line: &str| re.as_ref().map_or_else(|| line.contains(query), |regex| regex.is_match(line));
        let pattern = str_arg(args, "glob");
        let glob = (!list && !pattern.is_empty()).then(|| Glob::new(pattern)).transpose()?.map(|g| g.compile_matcher());
        let mut left = args["limit"].as_u64().unwrap_or(50).clamp(1, 200);
        let mut output = String::new();
        let (mut skipped, mut withheld) = (0, 0);
        // Start inside the approved project so subdirectory searches also see its ignore files.
        let project = resolve_path(".", ctx.workspace);
        let start = if root.starts_with(&project) { &project } else { &root };
        let depth = root.components().count() - start.components().count();
        let selected = root.clone();
        let walk = WalkBuilder::new(start)
            .parents(false)
            .git_global(false)
            .require_git(false)
            .filter_entry(move |entry| selected.starts_with(entry.path()) || entry.path().starts_with(&selected))
            .max_depth(list.then_some(depth + 1))
            .sort_by_file_name(Ord::cmp)
            .build();
        for item in walk {
            if ctx.cancel.is_cancelled() {
                anyhow::bail!("Stopped");
            }
            if left == 0 || output.len() >= OUTPUT_CHAR_CAP {
                break;
            }
            let entry = match item {
                Ok(entry) => entry,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            if entry.depth() <= depth {
                continue;
            }
            let Some(kind) = entry.file_type() else { continue };
            let dir = kind.is_dir();
            if !(kind.is_file() || list && dir) {
                continue;
            }
            let path = entry.path();
            let relative = path.strip_prefix(&root)?;
            if glob.as_ref().is_some_and(|g| !g.is_match(relative)) {
                continue;
            }
            let name = relative.to_string_lossy().replace('\\', "/");
            if list || query.is_empty() {
                output.push_str(&name);
                if dir {
                    output.push('/');
                }
                output.push('\n');
                left -= 1;
                continue;
            }
            if super::sensitive_file(&entry.file_name().to_string_lossy()) {
                withheld += 1;
                continue;
            }
            if !entry.metadata().is_ok_and(|m| m.len() <= super::files::READ_MAX_BYTES) {
                skipped += 1;
                continue;
            }
            let Ok(text) = super::files::read_text(path) else {
                skipped += 1;
                continue;
            };
            if text.contains('\0') {
                skipped += 1;
                continue;
            }
            let mut before = std::collections::VecDeque::new();
            let mut after = 0;
            for (i, line) in text.lines().enumerate() {
                if ctx.cancel.is_cancelled() {
                    anyhow::bail!("Stopped")
                }
                let hit = left > 0 && matches(line);
                if hit {
                    while let Some((n, previous)) = before.pop_front() {
                        output.push_str(&format!("{name}-{n}- {}\n", cut(previous, 400)));
                        if output.len() >= OUTPUT_CHAR_CAP {
                            break;
                        }
                    }
                    if output.len() >= OUTPUT_CHAR_CAP {
                        break;
                    }
                    output.push_str(&format!("{name}:{}: {}\n", i + 1, cut(line, 400)));
                    left -= 1;
                    after = context;
                } else if after > 0 {
                    output.push_str(&format!("{name}-{}- {}\n", i + 1, cut(line, 400)));
                    after -= 1;
                } else if context > 0 {
                    before.push_back((i + 1, line));
                    if before.len() > context {
                        before.pop_front();
                    }
                }
                if left == 0 && after == 0 || output.len() >= OUTPUT_CHAR_CAP {
                    break;
                }
            }
        }
        if output.is_empty() {
            output.push_str("No matches.\n");
        }
        if left == 0 || output.len() >= OUTPUT_CHAR_CAP {
            output.push_str("[Result limit reached. Narrow the search.]\n");
        }
        if skipped > 0 {
            output.push_str(&format!("[Skipped {skipped} unreadable, binary or large entries.]\n"));
        }
        if withheld > 0 {
            output.push_str(&format!(
                "[Left out {withheld} key or credential files. Read one by its path if the task needs it.]"
            ));
        }
        Ok(output.trim_end().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cancel;

    #[test]
    fn browse_filters_ignored_files_and_returns_relative_locations() {
        let root = crate::test_temp::path("agent-browse");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join(".gitignore"), "ignored.rs\nsrc/excluded.rs\n").unwrap();
        fs::write(root.join("src/excluded.rs"), "needle").unwrap();
        fs::write(root.join("ignored.rs"), "needle").unwrap();
        fs::write(root.join("src/lib.rs"), "header\nneedle\nneedle").unwrap();
        fs::write(root.join("other.txt"), "needle").unwrap();
        let ctx = ToolContext { workspace: &root, temp_dir: None, cancel: &Cancel::new(), writer: None };
        let list = Browse::List.execute(&json!({}), &ctx);
        assert_eq!(list.output, "other.txt\nsrc/");
        let search = |args: Value| Browse::Search.execute(&args, &ctx);
        assert_eq!(search(json!({"glob":"*.rs"})).output, "src/lib.rs");
        let found = search(json!({"query":"needle","glob":"*.rs","limit":1}));
        assert!(found.output.starts_with("src/lib.rs:2: needle\n[Result limit"), "{found:?}");
        assert!(search(json!({"glob":"["})).failed);
        let regex = search(json!({"glob":"*.rs","query":"^NEE.+","regex":true,"ignore_case":true,"context":1}));
        assert_eq!(regex.output, "src/lib.rs-1- header\nsrc/lib.rs:2: needle\nsrc/lib.rs:3: needle");
        assert!(search(json!({"query":"[","regex":true})).failed);
        assert_eq!(search(json!({"query":"NEE.","ignore_case":true})).output, "No matches.");
        let limited = search(json!({"glob":"*.rs","query":"NEEDLE","ignore_case":true,"context":1,"limit":1}));
        assert!(limited.output.contains("src/lib.rs-3- needle"));
        let args = json!({"path":"src"});
        assert_eq!(Browse::List.describe(&args, &root).action, Action::Read(vec![resolve_path("src", &root)]));
        assert_eq!(search(args).output, "lib.rs");
    }

    #[test]
    fn a_search_names_a_key_file_and_says_that_it_left_its_text_out() {
        let root = crate::test_temp::path("agent-browse-keys");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("server.pem"), "needle").unwrap();
        fs::write(root.join("notes.txt"), "needle").unwrap();
        let ctx = ToolContext { workspace: &root, temp_dir: None, cancel: &Cancel::new(), writer: None };
        let search = |args: Value| Browse::Search.execute(&args, &ctx).output;
        assert_eq!(search(json!({"glob":"*"})), "notes.txt\nserver.pem");
        let found = search(json!({"query":"needle"}));
        assert_eq!(
            found,
            "notes.txt:1: needle\n[Left out 1 key or credential files. Read one by its path if the task needs it.]"
        );
    }
}
