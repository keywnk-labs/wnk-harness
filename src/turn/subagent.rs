//! One bounded, synchronous child per call. The parent waits for a final
//! report while approvals and cancellation stay with its original host.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};

use super::runner::{Shared, run_turn};
use super::threads::new_thread_id;
use crate::tools::{AgentTool, ToolContext, ToolOutcome, ToolPlan, resolve_path, truncate_head_tail};
use crate::util::{cut, lock};
use crate::{Action, Engine, Event, Request, Sink};

/// What a delegated turn is told of itself.
const PERSONA: &str = "Work only on the delegated task within this project. \
    Return a brief report with evidence, changed files and remaining issues.";

pub(super) struct Subagent<'a> {
    pub engine: &'a Engine,
    pub parent: &'a str,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub shared: &'a Shared,
    pub events: &'a Mutex<Sink>,
    pub count: AtomicUsize,
}

impl AgentTool for Subagent<'_> {
    fn name(&self) -> &str {
        "subagent"
    }

    fn description(&self) -> &str {
        "Delegate a focused task to an isolated local agent. It sees only your task and project guidance. Default read-only. Request edit mode only for explicitly authorized file changes. No shell, connectors or further delegation."
    }

    fn parameters(&self) -> Value {
        let modes: &[&str] = if self.engine.subagent_edits { &["read", "edit"] } else { &["read"] };
        json!({"type":"object","required":["task"],"additionalProperties":false,"properties":{
            "task":{"type":"string","minLength":1,"maxLength":4000},
            "mode":{"type":"string","enum":modes,"default":"read"}
        }})
    }

    fn describe(&self, args: &Value, workspace: &Path) -> ToolPlan {
        let task = args["task"].as_str().unwrap_or_default();
        let root = vec![resolve_path(".", workspace)];
        let (label, action) = if args["mode"] == "edit" {
            (tr!("Subagent (edit)", "子代理（可修改）"), Action::Write(root))
        } else {
            (tr!("Subagent (read only)", "子代理（唯讀）"), Action::Read(root))
        };
        ToolPlan { summary: format!("{label} {}", cut(task, 100)), detail: task.into(), action }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext<'_>) -> ToolOutcome {
        let task = args["task"].as_str().unwrap_or_default().trim();
        if task.is_empty() || task.chars().count() > 4000 {
            return ToolOutcome::failed("Expected a task of 1 to 4000 characters");
        }
        let edit = match args.get("mode") {
            None => false,
            Some(mode) if mode == "read" => false,
            Some(mode) if mode == "edit" && self.engine.subagent_edits => true,
            Some(mode) if mode == "edit" => return ToolOutcome::failed("Subagent edits are disabled by the host."),
            _ => return ToolOutcome::failed("Expected read or edit mode"),
        };
        if self.count.fetch_add(1, Ordering::Relaxed) >= 3 {
            return ToolOutcome::failed("Subagent limit reached. Finish the task directly.");
        }

        // Only the built-in project tools may cross this boundary.
        let tools: Vec<_> = self
            .engine
            .tools
            .iter()
            .filter(|tool| {
                matches!(tool.name(), "read" | "list" | "search" | "repo_map")
                    || (edit && matches!(tool.name(), "write" | "edit" | "patch"))
            })
            .map(|tool| tool.as_ref())
            .collect();
        let request = Request {
            prompt: task.into(),
            workspace: Some(ctx.workspace.into()),
            project_rules: true,
            model: match self.engine.routing() {
                Some(route) => route.for_child(edit).map(str::to_owned),
                None => self.model.map(str::to_owned),
            },
            effort: self.effort.map(str::to_owned),
            persona: PERSONA.into(),
            ..Default::default()
        };
        let id = new_thread_id();
        let mut report = String::new();
        let forward = |event| lock(self.events)(event);
        let mut child = |event| match event {
            Event::NeedsApproval(mut ask) => {
                ask.summary = format!("[Subagent] {}", ask.summary);
                forward(Event::NeedsApproval(ask));
            }
            Event::ToolCall { id: call, name, summary } => {
                report.clear();
                forward(Event::ToolCall { id: format!("{id}-{call}"), name, summary: format!("[Subagent] {summary}") });
            }
            Event::ToolResult { id: call, output, failed, warning } => {
                forward(Event::ToolResult { id: format!("{id}-{call}"), output, failed, warning });
            }
            Event::Diagnostics { id: call, path, text } => {
                forward(Event::Diagnostics { id: format!("{id}-{call}"), path, text })
            }
            Event::ToolImage { id: call, bytes } => forward(Event::ToolImage { id: format!("{id}-{call}"), bytes }),
            Event::Usage(_) => forward(event),
            Event::Text(text) => report.push_str(&text),
            _ => {}
        };
        let result = run_turn(self.engine, &tools, &request, self.shared, &mut child, &id, Some(self.parent));
        self.engine.forget(&id);
        match result {
            Err(error) => ToolOutcome::failed(format!("Subagent failed: {error:#}")),
            Ok(()) if report.trim().is_empty() => ToolOutcome::failed("Subagent stopped without a report"),
            Ok(()) => ToolOutcome { output: truncate_head_tail(report.trim(), 8000), failed: false },
        }
    }
}
