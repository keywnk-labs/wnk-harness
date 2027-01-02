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
    /// A nonempty reply continues the main turn with the host's feedback.
    fn stop(
        &self,
        _session: &str,
        _ctx: &ToolContext<'_>,
        _answer: &str,
        _round: usize,
    ) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    /// Before an approved call runs. An error vetoes the call. A note goes to the model with the result.
    fn before(&self, _call: &HookCall<'_>) -> anyhow::Result<Option<String>> {
        Ok(None)
    }

    /// After it ran. A note goes to the model beside the result. An error is a warning for the host
    /// and leaves the result as it is.
    fn after(&self, _call: &HookCall<'_>, _result: &ToolOutcome) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
}

impl Engine {
    pub(super) fn run_approved(
        &self,
        call: &HookCall<'_>,
        feedback: &mut Vec<String>,
        execute: impl FnOnce() -> ToolOutcome,
    ) -> (ToolOutcome, Option<String>) {
        let Some(hook) = &self.hook else { return (execute(), None) };
        match hook.before(call) {
            Ok(note) => feedback.extend(note),
            Err(error) => return (ToolOutcome::failed(format!("{}: {error:#}", super::threads::BLOCKED)), None),
        }
        if call.context.cancel.is_cancelled() {
            return (ToolOutcome::failed(super::threads::STOPPED), None);
        }
        let result = execute();
        // Warnings belong to the host. The model and plan history need the exact result.
        let warning = if call.context.cancel.is_cancelled() {
            None
        } else {
            match hook.after(call, &result) {
                Ok(note) => {
                    feedback.extend(note);
                    None
                }
                Err(error) => Some(format!("After hook failed: {error:#}")),
            }
        };
        (result, warning)
    }
}
