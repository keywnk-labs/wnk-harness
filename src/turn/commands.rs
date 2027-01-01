//! Explicit thread operations. Ordinary prompt text never invokes a local command.
use super::runner::{Reply, Shared, TurnHandle};
use crate::{Action, Approval, Engine, Event, Sink};
use anyhow::{Context, ensure};
use std::{path::Path, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Local {
    Compact,
    Plan,
    Checkpoints,
    Rollback,
}

impl Local {
    pub const ALL: [Self; 4] = [Self::Compact, Self::Plan, Self::Checkpoints, Self::Rollback];

    /// What it is called, without the slash it is typed after.
    pub fn name(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Plan => "plan",
            Self::Checkpoints => "checkpoints",
            Self::Rollback => "rollback",
        }
    }

    /// One line on what it does, for a list of commands.
    pub fn about(self) -> &'static str {
        match self {
            Self::Compact => tr!("Compact context in this thread", "壓縮目前會話的上下文"),
            Self::Plan => tr!("Show current plan", "顯示目前計畫"),
            Self::Checkpoints => tr!("List file checkpoints", "列出檔案復原點"),
            Self::Rollback => tr!("Undo the last file change", "復原最後一次檔案變更"),
        }
    }

    /// The command `text` is, typed whole: `/compact`.
    pub fn parse(text: &str) -> Option<Self> {
        let name = text.strip_prefix('/')?;
        Self::ALL.into_iter().find(|command| command.name() == name)
    }
    pub(crate) fn execute(
        self,
        engine: &Engine,
        id: &str,
        model: Option<&str>,
        dir: &Path,
        shared: Option<&Shared>,
        events: &mut (dyn FnMut(Event) + Send),
    ) -> anyhow::Result<String> {
        let store = engine.threads();
        match self {
            Self::Compact => {
                let cancel = crate::Cancel::new();
                let summary = engine.compact_with(id, model, shared.map_or(&cancel, |s| &s.cancel), events)?;
                Ok(summary.map_or_else(
                    || tr!("Nothing to compact.", "沒有需要壓縮的內容。").into(),
                    |compacted| {
                        if shared.is_none() {
                            return compacted.notes;
                        }
                        let title = if compacted.by_model {
                            tr!("Context compacted.", "已壓縮上下文。")
                        } else {
                            tr!("Context shortened with local excerpts.", "已使用本機摘錄縮短上下文。")
                        };
                        format!("{title}\n\n{}", compacted.notes)
                    },
                ))
            }
            Self::Plan => {
                Ok(store.plan(id)?.map_or_else(|| tr!("No plan yet.", "目前尚無計畫。").into(), |p| p.to_string()))
            }
            Self::Checkpoints => {
                let files = store.checkpoints(id)?;
                if files.is_empty() {
                    return Ok(tr!("No checkpoints.", "還沒有復原點。").into());
                }
                Ok(files
                    .iter()
                    .enumerate()
                    .map(|(i, p)| format!("{}. {}", i + 1, p.display()))
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
            Self::Rollback => {
                let expected = if let Some(shared) = shared {
                    let path = store.checkpoints(id)?.pop().context(tr!("No checkpoints.", "還沒有復原點。"))?;
                    events(Event::NeedsApproval(Approval {
                        id: "rollback".into(),
                        tool: "rollback".into(),
                        summary: tr!("Undo last file change", "復原上次檔案變更").into(),
                        detail: path.display().to_string(),
                        action: Action::Write(vec![path.clone()]),
                    }));
                    ensure!(
                        shared.wait_approval("rollback") == Some(Reply::Allowed),
                        "{}",
                        tr!("Rollback cancelled", "已取消復原")
                    );
                    Some(path)
                } else {
                    None
                };
                let path = store.rollback_expected(id, dir, expected.as_deref())?;
                Ok(trf!("Undid the last change to {}", "已復原 {} 的最後一次變更", path.display()))
            }
        }
    }
}

impl Engine {
    pub fn start_command(
        &self,
        command: Local,
        id: String,
        model: Option<String>,
        dir: std::path::PathBuf,
        mut events: Sink,
    ) -> TurnHandle {
        let shared = Arc::new(Shared::new());
        let active = shared.clone();
        let engine = self.clone();
        std::thread::spawn(move || {
            let result = command.execute(&engine, &id, model.as_deref(), &dir, Some(&active), &mut events);
            if active.is_stopped() {
                return;
            }
            match result {
                Ok(message) => {
                    events(Event::Text(message));
                    events(Event::Done { note: String::new() });
                }
                Err(e) => events(Event::Failed(format!("{e:#}"))),
            }
        });
        TurnHandle(shared)
    }
}
