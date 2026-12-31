//! Host callbacks around approved calls. An error before execution vetoes
//! the call. An error afterwards cannot undo an already completed operation.

use serde_json::Value;

use crate::tools::{ToolContext, ToolOutcome};
use crate::{Action, Engine};

pub struct HookCall<'a> {
    pub session: &'a str,
    pub tool: &'a str,
    pub args: &'a Value,
    pub action: &'a Action,
    pub context: &'a ToolContext<'a>,
}

pub trait ToolHook: Send + Sync {
    fn before(&self, _call: &HookCall<'_>) -> anyhow::Result<()> {
        Ok(())
    }

    fn after(&self, _call: &HookCall<'_>, _result: &ToolOutcome) -> anyhow::Result<()> {
        Ok(())
    }
}

impl Engine {
    pub(super) fn run_approved(
        &self,
        call: &HookCall<'_>,
        execute: impl FnOnce() -> ToolOutcome,
    ) -> (ToolOutcome, Option<String>) {
        let Some(hook) = &self.hook else { return (execute(), None) };
        if let Err(error) = hook.before(call) {
            return (ToolOutcome::failed(format!("{}: {error:#}", super::threads::BLOCKED)), None);
        }
        if call.context.cancel.is_cancelled() {
            return (ToolOutcome::failed(super::threads::STOPPED), None);
        }
        let result = execute();
        // Warnings belong to the host. The model and plan history need the exact result.
        let warning = if call.context.cancel.is_cancelled() {
            None
        } else {
            hook.after(call, &result).err().map(|error| format!("After hook failed: {error:#}"))
        };
        (result, warning)
    }
}
