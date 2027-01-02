//! On-disk OpenAI message transcripts for `wnk-harness` sessions, kept in
//! `<folder>/<thread_id>.jsonl` (one JSON message per
//! line).
//!
//! Keeping the exact `assistant` (`tool_calls`) and `tool` (`tool_call_id`)
//! messages untouched from turn to turn lets vLLM's Automatic Prefix Caching
//! reuse the KV cache across the whole conversation.
//!
//! The JSONL file is the full history. [`mend`] repairs interrupted calls on
//! resume. Context summaries and folded tool output only change the model's
//! view, so history and branches retain the original exchanges.
//!
//! A host can delete a thread with [`ThreadStore::remove`]. The engine calls
//! [`ThreadStore::prune`] to expire inactive threads after [`KEPT_FOR`].
//! Resuming a missing thread reports [`crate::CONVERSATION_LOST`].

mod checkpoints;
mod context;
mod pages;
mod tree;
mod writer;

pub(super) use pages::page_tools;
pub use tree::{Branch, SessionNode, TurnPreview};
pub(super) use writer::Writer;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, bail};
use serde_json::{Value, json};

/// What a host may call the folder its threads are kept in.
pub const FOLDER: &str = "wnk-harness-threads";
const ID_MAX: usize = 80;

// These user-role messages continue the same turn in the OpenAI transcript.
pub(super) const NOTICE: &str = "[Engine notice for this turn] ";
pub(super) const EMPTY_RETRY: &str =
    "Give the user a concise final answer now. Report any unfinished work. Do not call tools.";
pub(super) const CONTINUE_RETRY: &str =
    "Continue the truncated reply exactly where it ended. Finish briefly without repeating text or calling tools.";
/// Stored on the assistant row itself, so a crash before the retry cannot
/// make a partial answer look complete.
pub(super) const TRUNCATED: &str = "_wnk_truncated";

/// Stored on the engine notice that gave the model what the user added during the turn: those words
/// alone. A summary leaves out what the engine says, and has to keep what the user said.
pub(super) const INPUT: &str = "_wnk_input";

/// History-only metadata must never enter a provider's chat template.
pub(super) fn for_model(messages: &mut [Value]) {
    for message in messages.iter_mut().filter_map(Value::as_object_mut) {
        message.remove(TRUNCATED);
        message.remove(INPUT);
        message.remove(super::versions::FIELD);
    }
}

/// Most recent results protected from routine folding. Oversized batches can still be paged.
pub const KEEP_RECENT_TOOLS: usize = 4;
/// Tool results shorter than this are never compacted mid-turn.
const COMPACT_MIN_CHARS: usize = 400;
/// How long a thread nobody went on with is kept.
pub const KEPT_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// What stands for the result of a tool call that never got one.
const NO_RESULT: &str = "Result unknown after an interruption. Check the current state before repeating any action.";
/// What the result of a tool that was not run says, each where it is refused (`runner`, `hooks`). Who
/// sums up a conversation tells by this one list that nothing was done ([`not_run`]): a refusal that
/// is worded anew is added here, and not looked for by how it happens to begin.
pub(super) const DENIED: &str = "Permission denied by the user. Do not repeat this action unless asked.";
pub(super) const OUTSIDE: &str = "Subagent access is limited to the project directory.";
pub(super) const UNSEEN_RULES: &str =
    "Not applied. Check the newly loaded project guidance before proposing the edit again.";
pub(super) const SUPERSEDED: &str = "Skipped because the user supplied new instructions. Reconsider the next step.";
pub(super) const BESIDE_QUESTION: &str = "Skipped because ask_user is answered before anything else is done. Propose this call again if the answer still calls for it.";
pub(super) const BLOCKED: &str = "Blocked by before hook";
pub(super) const STOPPED: &str = "Stopped";

/// Whether `result` is of a tool that did not run, or of which it is not known.
pub(super) fn not_run(result: &str) -> bool {
    [DENIED, OUTSIDE, UNSEEN_RULES, SUPERSEDED, BESIDE_QUESTION, STOPPED, NO_RESULT].contains(&result)
        || result.starts_with(BLOCKED)
}

/// What a folded tool result starts with.
const FOLDED: &str = "[Earlier tool output";

static NEXT_THREAD: AtomicU64 = AtomicU64::new(1);

pub fn new_thread_id() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let seq = NEXT_THREAD.fetch_add(1, Ordering::Relaxed);
    // A fixed-width process ID keeps e.g. (pid 12, seq 3) distinct from (pid 1, seq 23).
    format!("{secs}{:010}{seq}", std::process::id())
}

/// Whether `id` is a safe thread filename stem (no path separators or `..`).
pub fn is_thread_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= ID_MAX && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[derive(Debug, Clone)]
pub struct ThreadStore {
    dir: PathBuf,
}

impl ThreadStore {
    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn file_of(&self, id: &str) -> anyhow::Result<PathBuf> {
        if !is_thread_id(id) {
            bail!("{}: invalid thread id", crate::CONVERSATION_LOST);
        }
        Ok(self.dir.join(format!("{id}.jsonl")))
    }

    /// The last successful progress update, including an interrupted turn.
    pub fn plan(&self, id: &str) -> anyhow::Result<Option<super::plan::Plan>> {
        let (messages, _) = self.snapshot(id)?;
        Ok(super::plan::latest(&messages))
    }

    /// Load every message recorded in thread `id`. If the file is missing,
    /// the error begins with [`CONVERSATION_LOST`](crate::CONVERSATION_LOST), by which a host
    /// knows to go on from a recap.
    pub fn load(&self, id: &str) -> anyhow::Result<Vec<Value>> {
        let (messages, repair) = self.snapshot(id)?;
        if repair {
            // Reread under the lock. Another writer may have finished appending that line.
            return self.writer(id)?.load();
        }
        Ok(messages)
    }

    fn snapshot(&self, id: &str) -> anyhow::Result<(Vec<Value>, bool)> {
        let path = self.file_of(id)?;
        let bytes = fs::read(&path).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => anyhow::anyhow!("{}: {id}", crate::CONVERSATION_LOST),
            _ => anyhow::Error::new(error).context(format!("cannot read {}", path.display())),
        })?;
        let mut lines = bytes.split(|byte| *byte == b'\n').filter(|line| !line.trim_ascii().is_empty()).peekable();
        let mut repair = !bytes.ends_with(b"\n");
        let mut messages = Vec::new();
        while let Some(line) = lines.next() {
            match serde_json::from_slice::<Value>(line) {
                Ok(value) => messages.push(value),
                Err(_) if lines.peek().is_none() => repair = true,
                Err(error) => return Err(error).with_context(|| format!("corrupted message in {}", path.display())),
            }
        }
        if messages.is_empty() {
            bail!("{}: {id}", crate::CONVERSATION_LOST);
        }
        Ok((messages, repair))
    }

    /// `message` is one message as OpenAI's chat API has it.
    pub fn append(&self, id: &str, message: &Value) -> anyhow::Result<()> {
        self.writer(id)?.append(message)
    }

    /// Make thread `id` hold `messages` and nothing else: written beside
    /// it and put in its place, so it is never half there.
    pub fn replace(&self, id: &str, messages: &[Value]) -> anyhow::Result<()> {
        self.writer(id)?.replace(messages)
    }

    /// Forget thread `id`, leaving any active writer's conversation alone.
    pub fn remove(&self, id: &str) {
        if let Ok(writer) = self.writer(id) {
            remove_transcript(&writer.path);
        }
    }

    /// Forget the threads nobody went on with for `kept_for`.
    pub fn prune(&self, kept_for: Duration) {
        let old = |metadata: std::io::Result<fs::Metadata>| {
            metadata
                .and_then(|file| file.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age >= kept_for)
        };
        let Ok(entries) = fs::read_dir(&self.dir) else { return };
        for entry in entries.flatten() {
            if !old(entry.metadata()) {
                continue;
            }
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else { continue };
            let Some((id, suffix)) = name.split_once('.') else { continue };
            if !matches!(suffix, "jsonl" | "jsonl.tmp" | "context.json.tmp" | "jsonl.lock") {
                continue;
            }
            let Ok(_writer) = self.writer(id) else { continue };
            // A turn may have finished between listing the directory and taking the lock.
            if !old(fs::metadata(&path)) {
                continue;
            }
            match path.extension().and_then(|ext| ext.to_str()) {
                Some("jsonl") => remove_transcript(&path),
                Some("tmp") => {
                    let _ = fs::remove_file(&path);
                }
                _ => {} // The writer releases an abandoned lock file on drop.
            }
        }
    }
}

/// Where the shell of thread `id` keeps its temporary files.
pub(super) fn scratch_dir(id: &str) -> PathBuf {
    std::env::temp_dir().join(".wnk").join(id)
}

fn remove_transcript(path: &Path) {
    if fs::remove_file(path).is_ok() {
        // A stray file such as `..jsonl` must not name a folder above the scratch root.
        if let Some(id) = path.file_stem().and_then(|stem| stem.to_str()).filter(|id| is_thread_id(id)) {
            let _ = fs::remove_dir_all(scratch_dir(id));
        }
        let _ = fs::remove_file(path.with_extension("branch.json"));
        checkpoints::forget(&path.with_extension("checkpoints"));
        let _ = fs::remove_file(path.with_extension("context.json"));
    }
}

fn role(message: &Value) -> &str {
    message.get("role").and_then(Value::as_str).unwrap_or_default()
}

/// The call that the tool result at `at` answers.
pub(crate) fn call_of(messages: &[Value], at: usize) -> Option<&Value> {
    let id = &messages[at]["tool_call_id"];
    let asked = messages[..at].iter().rev().find(|message| role(message) != "tool")?;
    asked["tool_calls"].as_array()?.iter().find(|call| call["id"] == *id)
}

/// A user-role message the engine added inside a turn, not a prompt of the user.
fn is_engine_prompt(text: &str) -> bool {
    text.starts_with(NOTICE) || matches!(text, EMPTY_RETRY | CONTINUE_RETRY)
}

/// Put `messages` into a shape a server takes, after a turn that was
/// stopped or failed: every tool call gets a result (one that says there
/// was none), and a question at the end that nobody answered goes, for it
/// is asked again. Returns whether anything changed.
pub fn mend(messages: &mut Vec<Value>) -> bool {
    let mut changed = false;
    while messages.last().is_some_and(|last| role(last) == "user") {
        messages.pop();
        changed = true;
    }
    let mut at = 0;
    while at < messages.len() {
        let calls: Vec<String> = messages[at]["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|call| call["id"].as_str().map(str::to_string))
            .collect();
        at += 1;
        if calls.is_empty() {
            continue;
        }
        // The results that are there follow at once.
        let mut answered = std::collections::HashSet::new();
        while at < messages.len() && role(&messages[at]) == "tool" {
            answered.insert(messages[at]["tool_call_id"].as_str().unwrap_or_default().to_string());
            at += 1;
        }
        for call in calls.into_iter().filter(|call| !answered.contains(call)) {
            messages.insert(at, json!({ "role": "tool", "tool_call_id": call, "content": NO_RESULT }));
            at += 1;
            changed = true;
        }
    }
    changed
}

/// Rough token estimate of `messages` (~4 ASCII chars or ~1 CJK char per
/// token), used as a mid-turn safety check before sending the next step.
pub fn estimate_tokens(messages: &[Value]) -> u64 {
    let mut chars_weight: u64 = 0;
    for msg in messages {
        chars_weight += value_weight(msg) + 16;
    }
    chars_weight / 4
}

fn char_weight(c: char) -> u64 {
    if c.is_ascii() { 1 } else { 4 }
}

fn value_weight(value: &Value) -> u64 {
    match value {
        Value::String(s) => s.chars().map(char_weight).sum(),
        Value::Array(items) => items.iter().map(value_weight).sum(),
        Value::Object(map) => map
            .iter()
            .map(|(k, v)| {
                // Base64 image data URLs are tokenized by vision patches, not characters.
                if k == "url" && v.as_str().is_some_and(|s| s.starts_with("data:image/")) {
                    4_096
                } else {
                    k.len() as u64 + value_weight(v)
                }
            })
            .sum(),
        _ => 4,
    }
}

/// Make room when a conversation approaches its model's window: the large
/// results of all tools but the `keep_recent` last are folded to a line
/// each. Only the model's view changes: the transcript on disk keeps the
/// full results. Returns whether anything was folded.
pub fn fold_old_tools(messages: &mut [Value], keep_recent: usize) -> bool {
    let tools: Vec<usize> = (0..messages.len()).filter(|ix| role(&messages[*ix]) == "tool").collect();
    let old = tools.len().saturating_sub(keep_recent);
    let mut folded = false;
    for ix in tools.into_iter().take(old) {
        let Some(content) = messages[ix].get("content").and_then(Value::as_str) else { continue };
        let chars = content.chars().count();
        if chars <= COMPACT_MIN_CHARS || content.starts_with(FOLDED) {
            continue;
        }
        let call = call_of(messages, ix);
        if call.is_some_and(|c| c["function"]["name"] == "update_plan") {
            continue;
        }
        let summary = tool_summary(call, content);
        messages[ix]["content"] =
            json!(format!("{FOLDED} ({chars} chars) omitted to stay within context window.]{summary}"));
        folded = true;
    }
    folded
}

/// Keep the operation and evidence of its result without copying source code or connector payloads.
fn tool_summary(call: Option<&Value>, content: &str) -> String {
    use crate::util::cut;
    let Some(function) = call.map(|c| &c["function"]) else { return String::new() };
    let name = function["name"].as_str().unwrap_or_default();
    let args = function["arguments"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok()).unwrap_or_default();
    let mut summary = format!("\n{}", cut(name, 64));
    if matches!(name, "read" | "list" | "search" | "write" | "edit" | "patch") {
        if let Some(path) = args["path"].as_str() {
            summary.push_str(&format!(" {}", cut(path, 120)));
        }
        let mut lines = crate::tools::read_lines(content);
        if name == "read"
            && let Some((first, _)) = lines.next()
        {
            let last = lines.last().map_or(first, |(number, _)| number);
            summary.push_str(&format!(" (lines {first}-{last})"));
        } else if let Some(detail) = content.lines().find(|line| line.starts_with("Error")) {
            summary.push_str(&format!("\n{}", cut(detail, 100)));
        }
    } else if name == "repo_map" {
        if let Some(query) = args["query"].as_str() {
            summary.push_str(&format!(" {}", cut(query, 100)));
        }
    } else if name == "shell" {
        let status = content.lines().last().unwrap_or_default();
        if status.starts_with("[exit code ") || status.starts_with("[timed out") || status == "[stopped]" {
            summary.push_str(&format!(" {}", cut(status, 50)));
        }
        if let Some(line) = content.lines().rev().find(|line| line.starts_with("test result:")) {
            summary.push_str(&format!("\n{}", cut(line, 100)));
        }
        if let Some(line) = content.lines().find(|line| line.starts_with("error") || line.ends_with(" ... FAILED")) {
            summary.push_str(&format!("\n{}", cut(line, 100)));
        }
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_threads_get_distinct_numeric_ids() {
        let new = new_thread_id();
        assert!(is_thread_id(&new) && new.bytes().all(|b| b.is_ascii_digit()));
        assert_ne!(new, new_thread_id());
    }

    #[test]
    fn a_last_line_that_was_cut_short_is_left_out_and_the_rest_is_read() {
        let dir = crate::test_temp::path("agent-thread-cut");
        let store = ThreadStore::at(dir.clone());
        store.append("cut", &serde_json::json!({"role": "user", "content": "hello"})).unwrap();
        let file = std::fs::read_dir(&dir).unwrap().flatten().next().unwrap().path();
        let summary = file.with_extension("context.json");
        std::fs::write(&summary, "{}").unwrap();
        let whole = std::fs::read_to_string(&file).unwrap();
        assert!(whole.ends_with('\n'));
        let cut = r#"{"role": "assist"#;
        std::fs::write(&file, format!("{whole}{cut}")).unwrap();
        assert_eq!(store.load("cut").unwrap().len(), 1);
        assert!(summary.exists());
        store.append("cut", &json!({"role":"assistant","content":"resumed"})).unwrap();
        assert_eq!(store.load("cut").unwrap()[1]["content"], "resumed");
        // Even a complete final object without its separator needs a newline.
        std::fs::write(&file, whole.trim_end()).unwrap();
        assert_eq!(store.load("cut").unwrap().len(), 1);
        store.append("cut", &json!({"role":"assistant","content":"again"})).unwrap();
        assert_eq!(store.load("cut").unwrap()[1]["content"], "again");
        // One that is cut in the middle of the file is not a conversation to go on with.
        std::fs::write(&file, format!("{cut}\n{whole}")).unwrap();
        assert!(store.load("cut").is_err());
    }

    #[test]
    fn stores_loads_and_rejects_traversal_or_missing_threads() {
        let dir = crate::test_temp::path("agent-threads");
        let _ = fs::remove_dir_all(&dir);
        let store = ThreadStore::at(&dir);

        assert!(store.load("missing-1").unwrap_err().to_string().contains(crate::CONVERSATION_LOST));
        assert!(store.append("../escape", &json!({"role": "user", "content": "hi"})).is_err());

        let id = new_thread_id();
        store.append(&id, &json!({"role": "system", "content": "sys"})).unwrap();
        store.append(&id, &json!({"role": "user", "content": "hello"})).unwrap();
        let loaded = store.load(&id).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[1]["content"], "hello");

        // What a thread holds can be put in its place whole; a thread goes
        // with its session, and one nobody went on with goes by itself.
        store.replace(&id, &loaded[..1]).unwrap();
        assert_eq!(store.load(&id).unwrap(), loaded[..1]);
        store.prune(Duration::from_secs(3600));
        assert!(store.load(&id).is_ok());
        store.prune(Duration::ZERO);
        assert!(store.load(&id).unwrap_err().to_string().contains(crate::CONVERSATION_LOST));
        store.append(&id, &json!({"role": "system", "content": "sys"})).unwrap();
        fs::create_dir_all(scratch_dir(&id)).unwrap();
        store.remove(&id);
        assert!(!scratch_dir(&id).exists());
        store.remove("../escape");
        assert!(store.load(&id).is_err());
    }

    #[test]
    fn compacts_only_old_large_tool_outputs_when_over_budget() {
        let big = "x".repeat(1_000);
        let messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "go"}),
            json!({"role": "tool", "tool_call_id": "1", "content": big}),
            json!({"role": "tool", "tool_call_id": "2", "content": "short"}),
            json!({"role": "tool", "tool_call_id": "3", "content": big}),
        ];
        // Over budget, older large tool outputs are folded; the latest `keep_recent` stay.
        let mut compacted = messages.clone();
        assert!(fold_old_tools(&mut compacted, 1));
        assert!(compacted[2]["content"].as_str().unwrap().contains("omitted to stay within context window"));
        assert_eq!(compacted[3]["content"], "short");
        assert_eq!(compacted[4]["content"], big);
        // What is folded is not folded again: the file is not written for nothing.
        assert!(!fold_old_tools(&mut compacted, 1));
        assert!(!fold_old_tools(&mut messages.clone(), 3));
    }

    #[test]
    fn folded_reads_record_the_returned_range_without_prompting_a_rescan() {
        let call = json!({"function":{"name":"read","arguments":"{\"path\":\"paper.txt\",\"limit\":500}"}});
        let output = "4: one\n5: two\n\n[Showing lines 4-5 of 500. Next offset=6 if needed.]";
        assert_eq!(tool_summary(Some(&call), output), "\nread paper.txt (lines 4-5)");
        assert_eq!(tool_summary(Some(&call), "500: last"), "\nread paper.txt (lines 500-500)");
    }

    #[test]
    fn folding_preserves_the_status_and_the_correct_call_in_a_batch() {
        let mut messages = vec![
            json!({"role":"assistant","tool_calls":[
                {"id":"a","function":{"name":"read","arguments":"{\"path\":\"lib.rs\"}"}},
                {"id":"b","function":{"name":"shell","arguments":"{}"}}
            ]}),
            json!({"role":"tool","tool_call_id":"a","content":"private source\n".repeat(60)}),
            json!({"role":"tool","tool_call_id":"b","content":format!("{}test example ... FAILED\ntest result: FAILED. 1 passed\n\n[exit code 1 · 0.2s]","debug logs\n".repeat(60))}),
        ];
        assert!(fold_old_tools(&mut messages, 0));
        let read = messages[1]["content"].as_str().unwrap();
        let shell = messages[2]["content"].as_str().unwrap();
        assert!(read.contains("read lib.rs") && !read.contains("private source"));
        assert!(shell.contains("exit code 1") && shell.contains("example ... FAILED") && shell.contains("1 passed"));
    }

    #[test]
    fn a_thread_left_by_a_stopped_or_failed_turn_is_put_right() {
        let call = |id: &str| json!({"id": id, "type": "function", "function": {"name": "read", "arguments": "{}"}});
        // Stopped between two tools, then asked something that failed before it was answered.
        let mut messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": null, "tool_calls": [call("a"), call("b")]}),
            json!({"role": "tool", "tool_call_id": "a", "content": "done"}),
            json!({"role": "user", "content": "and now?"}),
        ];
        assert!(mend(&mut messages));
        let roles: Vec<&str> = messages.iter().map(role).collect();
        assert_eq!(roles, ["system", "user", "assistant", "tool", "tool"]);
        assert_eq!(
            (messages[4]["tool_call_id"].as_str(), messages[4]["content"].as_str()),
            (Some("b"), Some(NO_RESULT))
        );
        // What is right is left as it is.
        assert!(!mend(&mut messages));
        assert!(NO_RESULT.contains("unknown"));
        let mut whole =
            vec![json!({"role": "system", "content": "sys"}), json!({"role": "assistant", "content": "hi"})];
        assert!(!mend(&mut whole));
    }
}
