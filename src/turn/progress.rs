//! Count whole tool rounds, not the number of calls in a parallel batch.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::Action;
use crate::tools::shell::without_duration;
use crate::tools::{ToolOutcome, read_lines};

const MAX_STEPS: usize = 40;

#[derive(Default)]
pub(super) struct Progress {
    lines: HashMap<PathBuf, HashMap<usize, u64>>,
    commands: HashSet<u64>,
    inspections: HashSet<u64>,
    // A directory can change and later go back to its original state.
    // Compare each inspection only with the last result of that query.
    last_browse: HashMap<u64, u64>,
    repeats: usize,
    repeated_rounds: usize,
}

pub(super) enum Next {
    Continue,
    Remind(&'static str),
    Finish(&'static str),
}

fn fingerprint(value: impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

impl Progress {
    /// Count only lines on the page the model gets. Different offsets may overlap.
    pub fn read(&mut self, path: &Path, output: &str) {
        if output == "(empty file)" {
            // An empty file invalidates all earlier lines.
            if self.lines.insert(path.to_owned(), HashMap::new()).is_some_and(|old| old.is_empty()) {
                self.repeats += 1;
            }
            return;
        }
        let mut lines = read_lines(output).peekable();
        if lines.peek().is_none() {
            return;
        }
        let seen = self.lines.entry(path.to_owned()).or_default();
        let mut changed = false;
        for (number, text) in lines {
            let hash = fingerprint(text);
            changed |= seen.insert(number, hash) != Some(hash);
        }
        if !changed {
            self.repeats += 1;
        }
    }

    /// Host-provided snapshots use the complete query. Different pages, sheets,
    /// searches and image regions may all return the same short description.
    pub fn inspect(&mut self, name: &str, args: &str, result: &ToolOutcome) {
        if !result.failed && !self.inspections.insert(fingerprint((name, args, &result.output))) {
            self.repeats += 1;
        }
    }

    pub fn record(&mut self, name: &str, args: &Value, action: &Action, result: &ToolOutcome) {
        if result.failed {
            return;
        }
        if matches!(action, Action::Write(_)) {
            self.last_browse.clear();
            self.lines.clear();
        }
        let repeated = match name {
            "search" | "list" => {
                let Action::Read(paths) = action else { return };
                // Use the resolved location. A different limit supplies new evidence
                // only when it actually changes what the tool returns.
                let filter = (name == "search")
                    .then(|| (args["query"].as_str().unwrap_or_default(), args["glob"].as_str().unwrap_or_default()));
                let key = fingerprint((name, paths, filter));
                let current = fingerprint(&result.output);
                self.last_browse.insert(key, current) == Some(current)
            }
            "repo_map" => return self.inspect(name, args["query"].as_str().unwrap_or(""), result),
            "shell" => {
                // Exclude short status polls.
                let Some(command) = args["command"].as_str() else { return };
                let output = without_duration(&result.output);
                output.len() >= 1024 && !self.commands.insert(fingerprint((command, output)))
            }
            _ => false,
        };
        if repeated {
            self.repeats += 1;
        }
    }

    /// Guidance can change even when the file results stayed the same.
    pub fn new_guidance(&mut self) {
        self.repeats = 0;
    }

    pub fn after_batch(&mut self, step: usize, calls: usize) -> Next {
        self.repeated_rounds = if self.repeats == calls { self.repeated_rounds + 1 } else { 0 };
        self.repeats = 0;
        if step >= MAX_STEPS {
            Next::Finish(tr!("Tool step limit reached", "已達工具步數上限"))
        } else if self.repeated_rounds >= 4 {
            Next::Finish(tr!("Repeated results with no new information", "連續重複取得相同資料"))
        } else if self.repeated_rounds == 2 {
            Next::Remind(
                "The last two rounds returned only information already seen this turn. \
                Use the evidence to produce the requested result now. Check only specific missing facts.",
            )
        } else if step == MAX_STEPS - 4 {
            Next::Remind("Four tool rounds remain. Prioritize the requested deliverable and verify it now.")
        } else {
            Next::Continue
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn repeated_navigation_warns_then_finishes_even_in_a_batch() {
        let mut progress = Progress::default();
        let action = Action::Read(vec!["src".into()]);
        let found = ToolOutcome { output: "one.rs".into(), failed: false };
        for step in 1..=5 {
            progress.record("list", &json!({}), &action, &found);
            progress.record("search", &json!({"glob":"*.rs"}), &action, &found);
            let next = progress.after_batch(step, 2);
            assert_eq!(matches!(next, Next::Remind(_)), step == 3);
            assert_eq!(matches!(next, Next::Finish(_)), step == 5);
        }
    }

    #[test]
    fn different_searches_can_return_the_same_empty_result() {
        let mut progress = Progress::default();
        let empty = ToolOutcome { output: "No matches.".into(), failed: false };
        for (step, (dir, query, glob)) in [
            ("src", "a", "*.rs"),
            ("src", "a", "*.rs"),
            ("src", "b", "*.rs"),
            ("src", "b", "*.rs"),
            ("src", "b", "*.ts"),
            ("src", "b", "*.ts"),
            ("app", "b", "*.ts"),
            ("app", "b", "*.ts"),
        ]
        .into_iter()
        .enumerate()
        {
            let args = json!({"query":query, "glob":glob});
            progress.record("search", &args, &Action::Read(vec![dir.into()]), &empty);
            assert!(matches!(progress.after_batch(step + 1, 1), Next::Continue));
        }
    }

    #[test]
    fn a_reverted_listing_counts_as_a_change() {
        let mut progress = Progress::default();
        let action = Action::Read(vec!["src".into()]);
        for (i, text) in ["a", "b", "a", "b", "a", "b"].into_iter().enumerate() {
            let result = ToolOutcome { output: text.into(), failed: false };
            progress.record("list", &json!({}), &action, &result);
            assert!(matches!(progress.after_batch(i + 1, 1), Next::Continue));
        }
    }

    #[test]
    fn external_lists_do_not_use_local_navigation_rules() {
        let mut progress = Progress::default();
        let remote = Action::Tool { source: "remote".into(), name: "list".into() };
        let result = ToolOutcome { output: "one".into(), failed: false };
        for step in 1..=6 {
            progress.record("list", &json!({}), &remote, &result);
            assert!(matches!(progress.after_batch(step, 1), Next::Continue));
        }
    }

    #[test]
    fn checking_a_directory_after_writing_starts_a_new_comparison() {
        let mut progress = Progress::default();
        let read = Action::Read(vec!["src".into()]);
        let write = Action::Write(vec!["src/lib.rs".into()]);
        let result = ToolOutcome { output: "lib.rs".into(), failed: false };
        progress.record("list", &json!({}), &read, &result);
        progress.after_batch(1, 1);
        progress.record("edit", &json!({}), &write, &result);
        progress.after_batch(2, 1);
        for step in 3..=4 {
            progress.record("list", &json!({}), &read, &result);
            assert!(matches!(progress.after_batch(step, 1), Next::Continue));
        }
    }

    #[test]
    fn repeated_snapshot_queries_warn_then_finish_but_a_new_page_counts_as_progress() {
        let mut progress = Progress::default();
        let result = ToolOutcome { output: "page".into(), failed: false };
        let mut inspect = |step, page| {
            progress.inspect("read_attachment", &json!({"id":"file", "page":page}).to_string(), &result);
            progress.after_batch(step, 1)
        };
        assert!(matches!(inspect(1, 1), Next::Continue));
        assert!(matches!(inspect(2, 1), Next::Continue));
        assert!(matches!(inspect(3, 1), Next::Remind(_)));
        assert!(matches!(inspect(4, 2), Next::Continue));
        assert!(matches!(inspect(5, 2), Next::Continue));
        assert!(matches!(inspect(6, 1), Next::Remind(_)));
        assert!(matches!(inspect(7, 2), Next::Continue));
        assert!(matches!(inspect(8, 1), Next::Finish(_)));
    }

    #[test]
    fn repeated_maps_count_only_for_the_same_query_and_result() {
        let mut progress = Progress::default();
        let result = ToolOutcome { output: "lib.rs".into(), failed: false };
        for step in 1..=5 {
            progress.record("repo_map", &json!({"query":"widget"}), &Action::Read(vec![]), &result);
            let next = progress.after_batch(step, 1);
            assert_eq!(matches!(next, Next::Finish(_)), step == 5);
        }
        progress.record("repo_map", &json!({"query":"other"}), &Action::Read(vec![]), &result);
        assert!(matches!(progress.after_batch(6, 1), Next::Continue));
    }

    #[test]
    fn changed_lines_and_other_files_are_new_evidence() {
        let mut progress = Progress::default();
        for (step, path, output) in
            [(1, "a", "1: old"), (2, "a", "1: old"), (3, "a", "1: new"), (4, "a", "1: new"), (5, "b", "1: new")]
        {
            progress.read(Path::new(path), output);
            assert!(matches!(progress.after_batch(step, 1), Next::Continue));
        }
    }

    #[test]
    fn reverted_lines_are_new_evidence_but_an_unchanged_empty_file_is_not() {
        let mut progress = Progress::default();
        let path = Path::new("source");
        for (i, line) in ["1: a", "1: b", "1: a", "1: b", "(empty file)", "1: a"].into_iter().enumerate() {
            progress.read(path, line);
            assert!(matches!(progress.after_batch(i + 1, 1), Next::Continue));
        }
        for step in 7..=11 {
            progress.read(path, "(empty file)");
            assert_eq!(matches!(progress.after_batch(step, 1), Next::Finish(_)), step == 11);
        }
    }

    #[test]
    fn repeated_large_shell_results_ignore_duration_but_not_command_or_content() {
        let mut progress = Progress::default();
        let mut shell = |step, command: &str, body: &str| {
            let output = format!("{body}\n\n[exit code 0 · {step}.0s]");
            progress.record(
                "shell",
                &json!({"command":command}),
                &Action::Run(command.into()),
                &ToolOutcome { output, failed: false },
            );
            progress.after_batch(step, 1)
        };
        let page = "source line\n".repeat(150);
        for step in 1..=5 {
            assert!(matches!(shell(step, "status", "waiting"), Next::Continue));
        }
        assert!(matches!(shell(6, "first", &page), Next::Continue));
        assert!(matches!(shell(7, "first", &page), Next::Continue));
        assert!(matches!(shell(8, "other", &page), Next::Continue));
        assert!(matches!(shell(9, "first", &page), Next::Continue));
        assert!(matches!(shell(10, "first", &format!("{page}change")), Next::Continue));
        assert!(matches!(shell(11, "other", &page), Next::Continue));
        assert!(matches!(shell(12, "first", &page), Next::Remind(_)));
        assert!(matches!(shell(13, "other", &page), Next::Continue));
        assert!(matches!(shell(14, "first", &page), Next::Finish(_)));
    }
}
