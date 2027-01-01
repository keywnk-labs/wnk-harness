//! Plans live in successful tool exchanges, so resuming or branching follows
//! the same transcript as the task itself.

use std::fmt;
use std::path::Path;

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Action;
use crate::tools::{AgentTool, ToolContext, ToolOutcome, ToolPlan};
use crate::turn::threads::call_of;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    InProgress,
    Completed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Step {
    pub step: String,
    pub status: Status,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Plan {
    pub steps: Vec<Step>,
}

impl Plan {
    fn parse(args: &Value) -> anyhow::Result<Self> {
        let plan: Self = serde_json::from_value(args.clone())?;
        ensure!((1..=24).contains(&plan.steps.len()), "Expected 1 to 24 steps");
        let mut active = 0;
        for item in &plan.steps {
            ensure!(
                !item.step.trim().is_empty()
                    && item.step.chars().count() <= 240
                    && !item.step.contains(char::is_control),
                "Use a single line of 1 to 240 characters per step"
            );
            active += usize::from(item.status == Status::InProgress);
        }
        ensure!(active <= 1, "Only one step can be in progress");
        Ok(plan)
    }

    pub fn next_step(&self) -> Option<&Step> {
        self.steps
            .iter()
            .find(|s| s.status == Status::InProgress)
            .or_else(|| self.steps.iter().find(|s| s.status == Status::Pending))
    }

    pub fn resume_prompt(&self) -> anyhow::Result<String> {
        let next = self.next_step().context("The plan is complete")?;
        Ok(format!(
            "Continue the existing plan. Check the current state before resuming. Next step: {}\n{self}",
            next.step
        ))
    }
}

impl fmt::Display for Plan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let done = self.steps.iter().filter(|s| s.status == Status::Completed).count();
        write!(f, "Plan {done}/{}", self.steps.len())?;
        for item in &self.steps {
            let mark = match item.status {
                Status::Pending => ' ',
                Status::InProgress => '>',
                Status::Completed => 'x',
            };
            write!(f, "\n[{mark}] {}", item.step)?;
        }
        Ok(())
    }
}

pub(crate) enum UpdatePlan {
    Progress,
    Proposal,
}

impl AgentTool for UpdatePlan {
    fn name(&self) -> &str {
        "update_plan"
    }

    fn description(&self) -> &str {
        if matches!(self, Self::Proposal) {
            return "Record the proposed steps for user review. All steps must be pending.";
        }
        "Set or update this conversation's complete task list. Mark at most one step in_progress. Keep completed steps. This only records progress."
    }

    fn parameters(&self) -> Value {
        let statuses: &[&str] = match self {
            Self::Proposal => &["pending"],
            Self::Progress => &["pending", "in_progress", "completed"],
        };
        json!({"type":"object","required":["steps"],"properties":{"steps":{
            "type":"array","minItems":1,"maxItems":24,"items":{"type":"object","required":["step","status"],
            "properties":{"step":{"type":"string","minLength":1,"maxLength":240},
            "status":{"type":"string","enum":statuses}}}
        }}})
    }

    fn describe(&self, args: &Value, _: &Path) -> ToolPlan {
        ToolPlan {
            summary: Plan::parse(args).map_or_else(|_| "Update plan".into(), |plan| plan.to_string()),
            detail: String::new(),
            action: Action::Tool { source: "wnk-harness".into(), name: self.name().into() },
        }
    }

    // It only adds a tool result to this conversation.
    fn needs_approval(&self) -> bool {
        false
    }

    fn execute(&self, args: &Value, _: &ToolContext<'_>) -> ToolOutcome {
        match Plan::parse(args) {
            Ok(plan) if matches!(self, Self::Proposal) && plan.steps.iter().any(|s| s.status != Status::Pending) => {
                ToolOutcome::failed("Plan mode only accepts pending steps. Leave execution to the user to authorize.")
            }
            Ok(plan) => ToolOutcome { output: plan.to_string(), failed: false },
            Err(error) => ToolOutcome::failed(error.to_string()),
        }
    }
}

/// Match the exact result to its call. A denied, invalid or interrupted
/// update cannot replace the last recorded plan.
pub(crate) fn latest(messages: &[Value]) -> Option<Plan> {
    for (i, msg) in messages.iter().enumerate().rev() {
        if msg["role"] != "tool" || !msg["content"].as_str().is_some_and(|s| s.starts_with("Plan ")) {
            continue;
        }
        let Some(call) = call_of(messages, i).filter(|call| call["function"]["name"] == "update_plan") else {
            continue;
        };
        if let Some(args) = call["function"]["arguments"].as_str().and_then(|s| serde_json::from_str(s).ok())
            && let Ok(plan) = Plan::parse(&args)
            && msg["content"] == plan.to_string()
        {
            return Some(plan);
        }
    }
    None
}

#[test]
fn require_a_single_active_step_and_valid_descriptions() {
    let step = json!({"step":"Check", "status":"in_progress"});
    assert!(Plan::parse(&json!({"steps":[step, step]})).is_err());
    assert!(Plan::parse(&json!({"steps":[{"step":" ", "status":"pending"}]})).is_err());
    assert!(Plan::parse(&json!({"steps":[]})).is_err());
}
