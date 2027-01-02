//! Wnk Harness runs coding agents against OpenAI-compatible model servers
//! such as vLLM through `/v1/chat/completions`.
//!
//! A host supplies paths for model configuration and conversation history
//! to an [`Engine`]. [`Engine::start`] runs a turn and reports [`Event`]s.
//! Tool operations wait for [`TurnHandle::answer`] on [`Event::NeedsApproval`].
//! Hosts that enable questions answer [`Event::NeedsInput`] with [`TurnHandle::respond`].
//!
//! - [`llm`] — the model server:
//!   - [`llm::models`] — `models.toml` (`[providers.<id>]`, `${ENV}` keys,
//!     `context_window`, `extra_body`)
//!   - [`llm::client`] — `/v1/models` and `/v1/chat/completions` over SSE,
//!     with both ways servers send reasoning (`reasoning_content`, a
//!     leading `<think>`)
//! - [`turn`] — a turn: [`Engine`], the loop that asks the model and runs
//!   its tools, and [`turn::threads`], a JSONL file per conversation holding
//!   the exchanges and attachment references
//! - [`tools`] — the pluggable [`AgentTool`](tools::AgentTool) trait and the
//!   local tools; [`tools::shell`], how the `shell` tool runs a command:
//!   the host's own way ([`ShellRunner`](tools::shell::ShellRunner)) or the
//!   one that comes along
//! - [`lang`] — the language of what it says to people
//! - [`util`] — what the rest shares: cutting text short, stopping, paths
//! - [`cli`] — the `wnk-harness` command: the agent in a terminal, hosted by nobody

#[macro_use]
pub mod lang;

pub mod cli;
pub mod llm;
pub mod lsp;
pub mod mcp;
pub mod skills;
#[cfg(test)]
mod test_temp;
pub mod tools;
pub mod turn;
pub mod usage;
pub mod util;

use std::path::PathBuf;

pub use self::lang::{Lang, set_lang};
pub use self::turn::engine::Engine;
pub use self::turn::question::Question;
pub use self::turn::runner::TurnHandle;
pub use self::util::Cancel;

/// What the failure of a turn begins with when the conversation it was to go on with is not there: its
/// file is gone, empty, or not one. A host tells by this, and not by words it wrote down for itself, that
/// the session can go on in a new conversation.
pub const CONVERSATION_LOST: &str = "conversation not found";

/// What a turn is asked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Request {
    pub prompt: String,
    /// Images to send for this turn. The host keeps the originals and may
    /// include attachment identifiers in `prompt` for later retrieval.
    pub images: Vec<PathBuf>,
    /// `provider/model-id`. `None`: the default of `models.toml`.
    pub model: Option<String>,
    /// A per-turn override of the provider’s `reasoning_effort` setting.
    pub effort: Option<String>,
    /// Where it works. `None`: the home folder. One that is no folder fails the turn.
    pub workspace: Option<PathBuf>,
    /// The host selected a local project and permits reading its instruction files.
    pub project_rules: bool,
    /// Display name of a host-managed workspace whose tools replace the local ones.
    pub workspace_label: Option<String>,
    /// Who it is, added to what it is told of itself when a thread starts.
    pub persona: String,
    /// Host context for this turn alone, added to the system message. Never saved to the thread or
    /// its summary. A server can reuse what it kept of a conversation only while the system message
    /// is the same: give here what seldom changes, and what differs from turn to turn in `prompt_context`.
    pub turn_context: String,
    /// Host context for this turn alone, sent before the prompt. Never saved to the thread or its summary.
    pub prompt_context: String,
    /// The thread to go on with ([`Event::Started`] names it). `None`: a new one.
    pub resume: Option<String>,
}

impl Request {
    /// Only an explicitly selected local project supplies guides and a project map.
    pub(crate) fn is_local_project(&self) -> bool {
        self.project_rules && self.workspace.is_some() && self.workspace_label.is_none()
    }
}

/// What a tool would do, whatever it is called: what the rules of a host look at.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Read these files or look in these folders.
    Read(Vec<PathBuf>),
    /// Change or write these files.
    Write(Vec<PathBuf>),
    /// Run this command line.
    Run(String),
    /// Use the tool `name` that the host brought from `source`: something
    /// outside the agent, which the host knows and the agent does not.
    Tool { source: String, name: String },
}

/// The agent wants to use a tool, and waits to be told it may.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approval {
    /// Names the request when it is answered ([`TurnHandle::answer`]).
    pub id: String,
    /// The tool, e.g. `shell`.
    pub tool: String,
    /// In a few words: `Edit app.rs`, `Shell: cargo test`.
    pub summary: String,
    /// What exactly: the command line, the change.
    pub detail: String,
    pub action: Action,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageKind {
    Conversation,
    Compaction,
    Subagent,
}

/// What happens in a turn, in the order it happens.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Additional input was appended to the parent turn's context.
    Steered(String),
    /// The turn runs in the thread `session` (to resume it later), with `model`.
    Started {
        session: String,
        model: String,
    },
    /// A piece of what the model thinks.
    Thinking(String),
    /// A piece of what the model says.
    Text(String),
    /// The last successful structured plan update in this turn, once its answer is complete.
    PlanUpdated(turn::plan::Plan),
    /// What one completed model request used, with the model and the price that applied.
    Usage(usage::Usage),
    /// How many tokens the conversation holds now.
    Context {
        tokens: u64,
    },
    /// A tool waits for a yes or a no.
    NeedsApproval(Approval),
    /// A question from the model or an approved tool, only with [`Engine::with_user_input`].
    NeedsInput(Question),
    ToolCall {
        id: String,
        name: String,
        summary: String,
    },
    /// A remote task created by this tool call. The server owns the task ID.
    ToolTask {
        id: String,
        task_id: String,
        status: tools::TaskStatus,
        message: Option<String>,
    },
    /// A live stdout or stderr chunk. Only the bounded final result enters history.
    ToolOutput {
        id: String,
        stderr: bool,
        text: String,
    },
    /// Errors or warnings returned for an approved write. The file was saved.
    Diagnostics {
        id: String,
        path: PathBuf,
        text: String,
    },
    /// Live progress for an approved tool. Never appended to conversation history.
    ToolProgress {
        id: String,
        progress: f64,
        total: Option<f64>,
        message: Option<String>,
    },
    /// A tool had the model look at a picture: a PNG, JPEG, WebP or GIF. Before its result.
    ToolImage {
        id: String,
        bytes: Vec<u8>,
    },
    ToolResult {
        id: String,
        output: String,
        failed: bool,
        /// A host callback failed after the tool ran. The model is not told.
        warning: Option<String>,
    },
    /// The turn is over; `note` says how long it took.
    Done {
        note: String,
    },
    /// The turn ended with this error.
    Failed(String),
}

/// Where the [`Event`]s of a turn go.
pub type Sink = Box<dyn FnMut(Event) + Send>;
/// The same, as what runs for a turn borrows it.
pub type Emit<'a> = &'a mut (dyn FnMut(Event) + Send);

/// The standalone CLI uses `$WNK_HARNESS_HOME` or `~/.wnk-harness`.
pub fn default_home() -> PathBuf {
    if let Some(home) = std::env::var_os("WNK_HARNESS_HOME").filter(|home| !home.is_empty()) {
        return PathBuf::from(home);
    }
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".wnk-harness")
}
