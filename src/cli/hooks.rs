//! Only an explicit CLI flag selects a trusted hook file. Never search the workspace.
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, bail};
use serde::Deserialize;

use crate::Action;
use crate::tools::{ToolOutcome, shell::StdShell};
use crate::turn::hooks::{HookCall, ToolHook};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Commands {
    before: BTreeMap<String, String>,
    after: BTreeMap<String, String>,
}

impl Commands {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let file = std::fs::read_to_string(path).with_context(|| format!("Cannot read {}", path.display()))?;
        Ok(toml::from_str(&file)?)
    }

    fn run(&self, call: &HookCall<'_>, result: Option<&ToolOutcome>) -> anyhow::Result<()> {
        let (phase, commands) = if result.is_some() { ("after", &self.after) } else { ("before", &self.before) };
        let Some(command) = commands.get(call.tool).or_else(|| commands.get("*")) else { return Ok(()) };
        let path = match call.action {
            Action::Read(paths) | Action::Write(paths) => paths.first().and_then(|p| p.to_str()).unwrap_or_default(),
            _ => "",
        };
        let status = match result {
            None => "",
            Some(outcome) if outcome.failed => "failed",
            Some(_) => "success",
        };
        let env = [
            ("WNK_SESSION", call.session),
            ("WNK_TOOL", call.tool),
            ("WNK_PHASE", phase),
            ("WNK_PATH", path),
            ("WNK_STATUS", status),
        ];
        let output = StdShell::run_with_env(command, call.context, Duration::from_secs(30), &env)?;
        if output.timed_out {
            bail!("{phase} hook timed out");
        }
        if !output.success() {
            bail!("{phase} hook for {} exited with status {:?}", call.tool, output.exit_code);
        }
        Ok(())
    }
}

impl ToolHook for Commands {
    fn before(&self, call: &HookCall<'_>) -> anyhow::Result<()> {
        self.run(call, None)
    }

    fn after(&self, call: &HookCall<'_>, result: &ToolOutcome) -> anyhow::Result<()> {
        self.run(call, Some(result))
    }
}
