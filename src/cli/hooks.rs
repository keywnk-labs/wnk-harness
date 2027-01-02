//! Only an explicit CLI flag selects a trusted hook file. Never search the workspace.
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, bail};
use serde::Deserialize;

use crate::Action;
use crate::tools::{ToolContext, ToolOutcome, shell::StdShell};
use crate::turn::hooks::{HookCall, ToolHook};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Commands {
    hooks: Vec<Command>,
    before: BTreeMap<String, String>,
    after: BTreeMap<String, String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
enum Phase {
    PreToolUse,
    PostToolUse,
    Stop,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Command {
    event: Phase,
    tool: Option<String>,
    command: String,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Reply {
    decision: Option<Decision>,
    feedback: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Decision {
    Allow,
    Block,
}

impl Commands {
    fn send(
        &self,
        phase: Phase,
        tool: Option<&str>,
        ctx: &ToolContext<'_>,
        mut payload: serde_json::Value,
    ) -> anyhow::Result<Option<String>> {
        let mut comments = Vec::new();
        payload["event"] = serde_json::json!(phase);
        payload["cwd"] = serde_json::json!(ctx.workspace);
        for hook in &self.hooks {
            if hook.event != phase || hook.tool.as_deref().is_some_and(|name| name != "*" && Some(name) != tool) {
                continue;
            }
            anyhow::ensure!(!ctx.cancel.is_cancelled(), "Hook stopped");
            let output = StdShell::run_with_input(&hook.command, ctx, serde_json::to_vec(&payload)?)?;
            anyhow::ensure!(!output.timed_out, "Hook timed out");
            anyhow::ensure!(output.success(), "Hook failed with status {:?}", output.exit_code);
            if output.stdout.trim().is_empty() {
                continue;
            }
            let reply: Reply = serde_json::from_str(output.stdout.trim()).context("Invalid hook reply")?;
            let feedback = reply.feedback.filter(|s| !s.trim().is_empty()).map(|s| crate::util::cut(&s, 2000));
            if matches!(reply.decision, Some(Decision::Block)) {
                let reason = feedback.unwrap_or_else(|| "Hook rejected this operation.".into());
                if phase == Phase::PreToolUse {
                    bail!("{reason}")
                }
                comments.push(reason);
            } else if let Some(note) = feedback {
                comments.push(note)
            }
        }
        Ok((!comments.is_empty()).then(|| crate::util::cut(&comments.join("\n"), 4000)))
    }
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
    fn feedback(&self, call: &HookCall<'_>, result: Option<&ToolOutcome>) -> anyhow::Result<Option<String>> {
        let phase = if result.is_some() { Phase::PostToolUse } else { Phase::PreToolUse };
        let payload = serde_json::json!({
            "session":call.session,"tool":call.tool,"arguments":call.args,"action":call.action,
            "result":result.map(|r|serde_json::json!({"failed":r.failed,"output":r.output}))
        });
        self.send(phase, Some(call.tool), call.context, payload)
    }

    fn stop(&self, session: &str, ctx: &ToolContext<'_>, answer: &str, round: usize) -> anyhow::Result<Option<String>> {
        self.send(Phase::Stop, None, ctx, serde_json::json!({"session":session,"answer":answer,"round":round}))
    }
    fn before(&self, call: &HookCall<'_>) -> anyhow::Result<()> {
        self.run(call, None)
    }

    fn after(&self, call: &HookCall<'_>, result: &ToolOutcome) -> anyhow::Result<()> {
        self.run(call, Some(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Event;
    use crate::turn::engine::tests::{answer, scripted, tool};
    use serde_json::json;
    #[test]
    fn json_hooks_see_approved_results_and_can_require_a_revision() {
        let command = if cfg!(windows) {
            r#"$v=[Console]::In.ReadToEnd() | ConvertFrom-Json; if ($v.event -eq 'PostToolUse' -and $v.result.output) {'{"feedback":"post-note"}'} elseif ($v.event -eq 'Stop' -and $v.round -eq 0) {'{"decision":"block","feedback":"fix-note"}'}"#
        } else {
            r#"read -r input; case "$input" in *PostToolUse*) echo '{"feedback":"post-note"}';; *Stop*'"round":0'*) echo '{"decision":"block","feedback":"fix-note"}';; esac"#
        };
        let hooks = Commands {
            hooks: [Phase::PostToolUse, Phase::Stop]
                .into_iter()
                .map(|event| Command { event, tool: None, command: command.into() })
                .collect(),
            ..Default::default()
        };
        let (engine, server, req) = scripted(vec![
            tool("list", json!({})),
            answer(json!({"content":"draft"}), "stop"),
            answer(json!({"content":"revised"}), "stop"),
        ]);
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = engine.with_hook(hooks).start(req, Box::new(move |event| drop(tx.send(event))));
        loop {
            match rx.recv_timeout(Duration::from_secs(15)).unwrap() {
                Event::NeedsApproval(ask) => handle.answer(&ask.id, true),
                Event::Done { .. } => break,
                Event::Failed(reason) => panic!("{reason}"),
                _ => {}
            }
        }
        let reqs = server.requests.lock().unwrap();
        assert!(reqs[1]["messages"].to_string().contains("post-note"));
        assert!(reqs[2]["messages"].to_string().contains("fix-note"));
    }
}
