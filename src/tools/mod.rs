//! Local tools and the interface for host-supplied tools.
//!
//! - `tool`: what a tool is ([`AgentTool`], [`ToolPlan`],
//!   [`ToolOutcome`]) and what the tools share
//! - `files`: `read`, `write`, `edit` and `patch`
//! - `search`: `list` and `search` for project navigation
//! - `repo_map`: entry points and definitions in the selected project
//! - [`shell`]: the `shell` tool, and how it runs a command line
//!
//! Each tool describes the [`Action`](crate::Action) it would perform
//! before running, so the host can apply its own rules to it before saying
//! yes.

mod files;
mod repo_map;
mod search;
pub mod shell;
mod tool;

use std::sync::Arc;

pub(crate) use self::files::read_lines;
use self::files::{Change, ReadTool, WriteTool};
pub use self::repo_map::repository_map;
use self::shell::{ShellRunner, ShellTool};
pub(crate) use self::tool::OUTPUT_CHAR_CAP;
pub use self::tool::{
    AgentTool, FileWriter, TaskStatus, ToolContext, ToolEvent, ToolOutcome, ToolPlan, openai_schemas, resolve_path,
    truncate_head_tail,
};

// A file that holds a key by its name: those of common tools, and the two of this library.
// A search is allowed for a whole folder, so it gives no text of such a file and says how many
// it left out. Each is read by its own path, with a decision of its own. The CLI asks by the same list.
pub(crate) fn sensitive_file(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    matches!(name.as_str(), "id_rsa" | "id_ed25519" | "credentials" | "credentials.json" | "models.toml" | "mcp.toml")
        || name.ends_with(".key")
        || name.ends_with(".pem")
        || name.ends_with(".pfx")
}

/// File access for hosts that offer only a reader.
pub fn read_tool() -> Box<dyn AgentTool> {
    Box::new(ReadTool)
}

pub(crate) fn project_readers() -> Vec<Box<dyn AgentTool>> {
    vec![read_tool(), Box::new(search::Browse::List), Box::new(search::Browse::Search), Box::new(repo_map::RepoMap)]
}

/// Commands are run by `shell`: the host's own way, or [`StdShell`](shell::StdShell).
pub fn core_tools(shell: Arc<dyn ShellRunner>) -> Vec<Box<dyn AgentTool>> {
    vec![
        read_tool(),
        Box::new(WriteTool),
        Box::new(Change::Edit),
        Box::new(ShellTool(shell)),
        Box::new(search::Browse::List),
        Box::new(search::Browse::Search),
        Box::new(Change::Patch),
        Box::new(repo_map::RepoMap),
        Box::new(crate::turn::plan::UpdatePlan::Progress),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_core_tools_have_stable_names() {
        let tools = core_tools(Arc::new(shell::StdShell));
        let names: Vec<&str> = tools.iter().map(|tool| tool.name()).collect();
        assert_eq!(names, ["read", "write", "edit", "shell", "list", "search", "patch", "repo_map", "update_plan"]);
        let tools: Vec<&dyn AgentTool> = tools.iter().map(|tool| tool.as_ref()).collect();
        let schemas = openai_schemas(&tools);
        assert_eq!(schemas[3]["function"]["name"], "shell");
    }
}
