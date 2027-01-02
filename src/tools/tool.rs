//! What a tool is: the [`AgentTool`] trait, what
//! it is handed to run ([`ToolContext`]), what it says it would do before
//! it runs ([`ToolPlan`]) and what it came to ([`ToolOutcome`]); and the
//! small things the tools share: where a path leads, how long an output
//! may get, and how much of a text a preview shows.

use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use crate::Action;
use crate::util::{Cancel, cut};

/// Maximum characters returned by `read`, `shell` or a tool of a connector in a single tool result.
pub(crate) const OUTPUT_CHAR_CAP: usize = 12_000;
/// Lines of new/edited content shown in the approval preview.
const PREVIEW_LINES: usize = 16;
pub(super) const PREVIEW_MAX_CHARS: usize = 2_000;

/// Where a remote task is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Working,
    /// It waits for an answer of the user.
    InputRequired,
    Completed,
    Failed,
    Cancelled,
}

impl std::fmt::Display for TaskStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Working => "working",
            Self::InputRequired => "input required",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        })
    }
}

/// An approved tool may need information from the host while it runs.
pub enum ToolEvent {
    /// Digest of the actual bytes read, including any lines outside the requested page.
    FileRead {
        path: PathBuf,
        digest: [u8; 32],
    },
    Output {
        stderr: bool,
        text: String,
    },
    /// A durable remote task handle and a change in its lifecycle.
    Task {
        task_id: String,
        status: TaskStatus,
        message: Option<String>,
    },
    /// A progress update for the active call. The host's return value is ignored.
    Progress {
        progress: f64,
        total: Option<f64>,
        message: Option<String>,
    },
    /// A reply goes to the tool only. None declines the request.
    Input {
        question: String,
        options: Vec<String>,
    },
}

/// Execution environment handed to a tool after approval.
#[derive(Clone, Copy)]
pub struct ToolContext<'a> {
    pub workspace: &'a Path,
    /// Scratch files belong to one local conversation. Remote and shell-free tools have no local scratch path.
    pub temp_dir: Option<&'a Path>,
    pub cancel: &'a Cancel,
    /// The engine checks and checkpoints an approved change here. `None` writes the file directly.
    pub writer: Option<&'a FileWriter<'a>>,
}

impl ToolContext<'_> {
    pub fn write(&self, path: &Path, text: &str) -> anyhow::Result<()> {
        match self.writer {
            Some(write) => write(path, text),
            None => Ok(std::fs::write(path, text)?),
        }
    }
}

/// What a tool plans to do, used for UI display and the checks of the host before
/// execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPlan {
    /// Short label shown in the conversation (`Read src/lib.rs`, `Shell: cargo test`).
    pub summary: String,
    /// Detailed preview shown when the session waits for user approval.
    pub detail: String,
    /// What it would do, for the rules of the host.
    pub action: Action,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    pub output: String,
    pub failed: bool,
}

impl ToolOutcome {
    pub(crate) fn failed(output: impl Into<String>) -> Self {
        Self { output: output.into(), failed: true }
    }
}

pub type FileWriter<'a> = dyn Fn(&Path, &str) -> anyhow::Result<()> + 'a;

/// A tool the `wnk-harness` agent loop can expose to an OpenAI-compatible model.
pub trait AgentTool: Send + Sync {
    /// Function name exposed in `tools[*].function.name`. Borrowed from
    /// the tool: a host may bring tools whose names it learns at run time.
    fn name(&self) -> &str;
    /// Concise model-facing instructions.
    fn description(&self) -> &str;
    /// JSON Schema of `tools[*].function.parameters`.
    fn parameters(&self) -> Value;
    /// Whether the model may be given this tool only once it has searched for it, when the
    /// tools of this kind are many ([`ToolSearch`](crate::mcp::ToolSearch)).
    fn deferrable(&self) -> bool {
        false
    }
    /// Describe the call for UI and approval before running.
    fn describe(&self, args: &Value, workspace: &Path) -> ToolPlan;
    /// Whether the host is asked before the tool runs. Only a tool that changes nothing outside
    /// the conversation says no: a record of progress, or a lookup in what the host already gave.
    fn needs_approval(&self) -> bool {
        true
    }
    /// Opt into parallel execution of independent text reads. Workers have no write access,
    /// images, progress notifications or user input.
    fn parallel_read(&self) -> bool {
        false
    }
    /// Execute the tool after approval. A file change goes through [`ToolContext::write`].
    fn execute(&self, args: &Value, ctx: &ToolContext<'_>) -> ToolOutcome;
    /// Approved execution for a tool that does more than answer with text. The engine runs
    /// every tool through this.
    ///
    /// The tool tells `host` what happens while it works and asks it for what the user must
    /// say ([`ToolEvent`]). A successful tool can also supply one PNG, JPEG, WebP or GIF
    /// beside its text. Include the attachment ID and region in the text for history. Only a
    /// vision model is shown the picture: its bytes stay in this turn, and the host is told
    /// of them once ([`Event::ToolImage`](crate::Event::ToolImage)).
    fn execute_with(
        &self,
        args: &Value,
        ctx: &ToolContext<'_>,
        _host: &mut dyn FnMut(ToolEvent) -> Option<String>,
    ) -> (ToolOutcome, Option<Vec<u8>>) {
        (self.execute(args, ctx), None)
    }
    /// Whether the tool saves a deliverable. The note of a turn says when its last save failed.
    /// A failed result with JSON error "invalid_argument" permits one reminder to correct it.
    fn saves(&self) -> bool {
        false
    }
    /// Opt an immutable, read-only source such as a document snapshot into
    /// repeated-result detection. Leave this off for polling and side effects.
    fn stable_result(&self) -> bool {
        false
    }
    /// Hide tools whose output is useful only with image input from text-only models.
    fn requires_vision(&self) -> bool {
        false
    }
}

/// OpenAI `tools` JSON array for `tools`.
pub fn openai_schemas(tools: &[&dyn AgentTool]) -> Value {
    let list: Vec<Value> = tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name(),
                    "description": tool.description(),
                    "parameters": tool.parameters(),
                }
            })
        })
        .collect();
    Value::Array(list)
}

/// Resolve `raw` against `workspace` and normalize `.` / `..` so the host
/// sees a clean absolute path even when creating a new file. A path that
/// leads through a link is said as where it really is: the host is asked
/// about the file that is touched, not about the name of the link.
pub fn resolve_path(raw: &str, workspace: &Path) -> PathBuf {
    let written = written_path(raw, workspace);
    // The deepest part that is there and is reached through a link.
    let mut through_link = None;
    let mut so_far = PathBuf::new();
    for part in written.components() {
        so_far.push(part.as_os_str());
        if std::fs::symlink_metadata(&so_far).is_ok_and(|meta| meta.file_type().is_symlink()) {
            through_link = Some(so_far.clone());
        }
    }
    let Some(link) = through_link else { return written };
    let Ok(real) = std::fs::canonicalize(&link) else { return written };
    // Windows says it in a form (`\?\C:\…`) that nothing else here speaks.
    let real = match real.to_str().and_then(|text| text.strip_prefix(r"\?\")) {
        Some(plain) if !plain.starts_with("UNC") => PathBuf::from(plain),
        _ => real,
    };
    match written.strip_prefix(&link) {
        Ok(rest) => real.join(rest),
        Err(_) => written,
    }
}

/// `raw` against `workspace`, with `.` and `..` taken out of the text.
fn written_path(raw: &str, workspace: &Path) -> PathBuf {
    let candidate = Path::new(raw.trim());
    let joined = if candidate.is_absolute() { candidate.to_path_buf() } else { workspace.join(candidate) };
    let mut normalized = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(normalized.components().next_back(), Some(Component::Normal(_)));
                if can_pop {
                    normalized.pop();
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Keep the first half and last half of `text` when it exceeds `max_chars`,
/// so both command headers and trailing compiler errors remain visible.
pub fn truncate_head_tail(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let half = max_chars / 2;
    let head: String = text.chars().take(half).collect();
    let tail: String = text.chars().skip(total - half).collect();
    let omitted = total - half * 2;
    format!("{head}\n\n[... omitted {omitted} chars ...]\n\n{tail}")
}

/// The string argument `key` of a call, empty if it is not one.
pub(super) fn str_arg<'a>(args: &'a Value, key: &str) -> &'a str {
    args.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// The first lines of `text`, for the preview of what a tool would write.
pub(super) fn preview_lines(text: &str) -> String {
    let mut lines: Vec<&str> = text.lines().take(PREVIEW_LINES + 1).collect();
    let more = lines.len() > PREVIEW_LINES;
    lines.truncate(PREVIEW_LINES);
    let mut joined = lines.join("\n");
    if more {
        joined.push_str("\n…");
    }
    cut(&joined, PREVIEW_MAX_CHARS)
}

#[cfg(test)]
mod link_tests {
    use super::*;

    #[test]
    fn a_path_through_a_link_is_said_as_where_it_leads() {
        let root = crate::test_temp::path("agent-links");
        let (work, secret) = (root.join("work"), root.join("secret"));
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&secret).unwrap();
        // As the disk has them: on macOS the temporary folder is reached through a link.
        #[cfg(unix)]
        let (work, secret) = (work.canonicalize().unwrap(), secret.canonicalize().unwrap());
        // A plain path stays as it was written, whether it is there or not.
        assert_eq!(resolve_path("a/../b.txt", &work), work.join("b.txt"));
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&secret, work.join("notes"));
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_dir(&secret, work.join("notes"));
        // Not everybody may make links on Windows: nothing to tell then.
        if linked.is_ok() {
            let asked = resolve_path("notes/key", &work);
            let real = std::fs::canonicalize(&secret).unwrap();
            assert_eq!(std::fs::canonicalize(asked.parent().unwrap()).unwrap(), real);
            assert!(!asked.starts_with(&work), "{}", asked.display());
            // A folder that is itself behind a link: what is in it is said
            // as the disk has it, and shown from the folder all the same.
            let through = root.join("through");
            #[cfg(unix)]
            std::os::unix::fs::symlink(&work, &through).unwrap();
            #[cfg(windows)]
            std::os::windows::fs::symlink_dir(&work, &through).unwrap();
            let inside = resolve_path("src/lib.rs", &through);
            assert!(!inside.starts_with(&through), "{}", inside.display());
            let shown = crate::util::short_path(&inside.to_string_lossy(), Some(&through));
            #[cfg(unix)]
            assert_eq!(shown, "src/lib.rs");
            #[cfg(windows)]
            let _ = shown;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_output_keeps_both_ends_and_a_path_is_made_whole() {
        let truncated = truncate_head_tail(&format!("HEAD{}TAIL", "m".repeat(500)), 40);
        assert!(truncated.starts_with("HEAD") && truncated.ends_with("TAIL") && truncated.contains("omitted"));
        assert_eq!(truncate_head_tail("short", 40), "short");

        let workspace = Path::new("/work/app");
        assert_eq!(resolve_path("src/../lib.rs", workspace), Path::new("/work/app/lib.rs"));
        assert_eq!(resolve_path(" ./a.rs ", workspace), Path::new("/work/app/a.rs"));

        let preview = preview_lines(&"line\n".repeat(40));
        assert!(preview.ends_with('…') && preview.lines().count() == PREVIEW_LINES + 1, "{preview}");
    }
}
