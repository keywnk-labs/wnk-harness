//! Local commands for browsing and forking transcripts. These never send a prompt.
use std::fmt::Write as _;

use anyhow::{Context, bail, ensure};

use crate::turn::threads::ThreadStore;

pub(super) fn tree(store: &ThreadStore, selected: Option<&str>) -> anyhow::Result<String> {
    let nodes = store.tree()?;
    let mut out = String::new();
    for node in &nodes {
        let marker = if Some(node.id.as_str()) == selected { '*' } else { ' ' };
        let indent = "  ".repeat(node.depth);
        let id = &node.id;
        write!(out, "{marker} {indent}{id}")?;
        if let Some(branch) = &node.branch {
            let turn = branch.turn;
            if node.depth == 0 {
                write!(out, "  ({}, #{turn})", branch.parent)?;
            } else {
                write!(out, "  {}", trf!("from turn {turn}", "從第 {turn} 回合分支"))?;
            }
        }
        out.push('\n');
    }
    if let Some(id) = selected {
        let turns = store.turns(id)?;
        writeln!(out, "\n{id}")?;
        if turns.is_empty() {
            writeln!(out, "{}", tr!("No completed turns.", "還沒有已完成的回合。"))?;
        }
        for (ix, turn) in turns.iter().enumerate() {
            writeln!(out, "  {}. {} → {}", ix + 1, turn.prompt, turn.reply)?;
        }
    } else if nodes.is_empty() {
        writeln!(out, "{}", tr!("No saved conversations.", "還沒有儲存的對話。"))?;
    }
    Ok(out)
}

pub(super) fn fork(store: &ThreadStore, parent: Option<&str>, turn: usize) -> anyhow::Result<String> {
    let id = parent.context(tr!("Select a conversation first.", "請先選擇對話。"))?;
    store.fork(id, turn)
}

pub(super) fn interactive(
    store: &ThreadStore,
    active: &mut Option<String>,
    line: &str,
) -> anyhow::Result<Option<String>> {
    let mut words = line.split_whitespace();
    let command = words.next().unwrap_or_default();
    let arg = words.next();
    let extra = words.next().is_some();
    let message = match command {
        "/tree" => {
            ensure!(!extra, "/tree [id]");
            tree(store, arg.or(active.as_deref()))?
        }
        "/fork" => {
            let Some(turn) = arg.and_then(|n| n.parse().ok()) else { bail!("/fork <turn>") };
            ensure!(!extra, "/fork <turn>");
            let id = fork(store, active.as_deref(), turn)?;
            let notice = trf!("Continuing on branch {id}\n", "已切換到分支 {id}\n");
            *active = Some(id);
            notice
        }
        "/switch" => {
            let Some(id) = arg else { bail!("/switch <id>") };
            ensure!(!extra, "/switch <id>");
            let history = tree(store, Some(id))?;
            *active = Some(id.into());
            history
        }
        _ => return Ok(None),
    };
    Ok(Some(message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{parse, run};
    use serde_json::json;

    #[test]
    fn inspect_fork_and_switch_without_a_model() {
        let dir = crate::test_temp::path("session-cli");
        let store = ThreadStore::at(dir.join("threads"));
        store
            .replace(
                "root",
                &[
                    json!({"role":"system","content":"system"}),
                    json!({"role":"user","content":"first"}),
                    json!({"role":"assistant","content":"answer"}),
                    json!({"role":"user","content":"second"}),
                    json!({"role":"assistant","content":"original ending"}),
                ],
            )
            .unwrap();
        let local = |line: &str| {
            let args = ["--home", dir.to_str().unwrap()].into_iter().chain(line.split_whitespace());
            let command = parse(args.map(String::from)).unwrap();
            let (mut output, mut notes) = (Vec::new(), Vec::new());
            let code = run(command, false, &mut &b""[..], &mut output, &mut notes).unwrap();
            assert_eq!(code, 0, "{}", String::from_utf8_lossy(&notes));
            String::from_utf8(output).unwrap()
        };
        let id = local("--resume root --fork 1");
        let listing = local(&format!("--tree -r {}", id.trim()));
        assert!(listing.contains(&format!("*   {}", id.trim())));
        assert!(listing.contains("1. first → answer") && !listing.contains("second"));

        let mut active = None;
        let mut execute = |line| interactive(&store, &mut active, line);
        assert!(execute("/fork 1").is_err());
        execute("/switch root").unwrap();
        execute("/fork 1").unwrap();
        assert!(execute("/switch missing").is_err());
        assert!(execute("/fork 2").is_err());
        assert!(execute("/tree root").unwrap().unwrap().contains("2. second"));
        assert!(!execute("/tree").unwrap().unwrap().contains("second"));
        assert_eq!(execute("hello").unwrap(), None);
        assert_ne!(active.as_deref(), Some("root"));
        assert_eq!(store.tree().unwrap().len(), 3);
    }

    #[test]
    fn reject_ambiguous_commands_before_creating_a_branch() {
        for input in ["--fork 1", "--fork 0 -r root", "--fork x -r root", "--fork 1 -r root --tree", "--tree hello"] {
            assert!(parse(input.split_whitespace().map(String::from)).is_err(), "{input}");
        }
    }
}
