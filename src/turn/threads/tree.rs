//! Branches are independent JSONL transcripts. A small sidecar relates a child
//! to its parent without putting host metadata into model requests.

use std::collections::BTreeMap;
use std::fs;

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{CONTINUE_RETRY, ThreadStore, is_engine_prompt, is_thread_id, new_thread_id, role};
use crate::util::cut;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Branch {
    pub parent: String,
    /// One-based number of the last completed turn copied from the parent.
    pub turn: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionNode {
    pub id: String,
    pub branch: Option<Branch>,
    pub depth: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnPreview {
    pub prompt: String,
    pub reply: String,
}

pub(super) fn text(message: &Value) -> &str {
    let content = &message["content"];
    content.as_str().or_else(|| content[0]["text"].as_str()).unwrap_or_default()
}

fn preview(text: &str) -> String {
    let line = cut(text.trim(), 90);
    line.replace(char::is_control, " ").split_whitespace().collect::<Vec<_>>().join(" ")
}

fn reply_preview(messages: &[Value], end: usize) -> String {
    let reply = text(&messages[end]);
    if end >= 2
        && role(&messages[end - 1]) == "user"
        && text(&messages[end - 1]) == CONTINUE_RETRY
        && role(&messages[end - 2]) == "assistant"
    {
        // The first fragment may end in whitespace significant to the joined answer.
        return preview(&format!("{}{reply}", text(&messages[end - 2])));
    }
    preview(reply)
}

/// Indices of the user's prompt and the final assistant reply. Tool calls,
/// results and engine-issued continuation prompts stay inside the turn.
pub(super) fn completed(messages: &[Value]) -> Vec<(usize, usize)> {
    let mut turns = Vec::new();
    let mut prompt = None;
    for (i, message) in messages.iter().enumerate() {
        if role(message) == "user" {
            if prompt.is_some() && is_engine_prompt(text(message)) {
                continue;
            }
            prompt = Some(i);
        } else if role(message) == "assistant"
            && message[super::TRUNCATED] != true
            && message["tool_calls"].as_array().is_none_or(Vec::is_empty)
            && !text(message).trim().is_empty()
            && !messages.get(i + 1).is_some_and(|next| role(next) == "user" && is_engine_prompt(text(next)))
            && let Some(start) = prompt.take()
        {
            turns.push((start, i));
        }
    }
    turns
}

impl ThreadStore {
    /// Completed turns in chronological order. No image payloads or tool output.
    pub fn turns(&self, id: &str) -> anyhow::Result<Vec<TurnPreview>> {
        let (messages, _) = self.snapshot(id)?;
        Ok(completed(&messages)
            .into_iter()
            .map(|(start, end)| TurnPreview {
                prompt: preview(text(&messages[start])),
                reply: reply_preview(&messages, end),
            })
            .collect())
    }

    /// Copy the prefix through a completed turn. The next request refreshes
    /// the child's system instructions, including its own scratch directory.
    pub fn fork(&self, parent: &str, turn: usize) -> anyhow::Result<String> {
        let (mut messages, _) = self.snapshot(parent)?;
        ensure!(role(&messages[0]) == "system", "conversation has no system message");
        let turns = completed(&messages);
        ensure!((1..=turns.len()).contains(&turn), "turn {turn} is unavailable ({} completed turns)", turns.len());
        let (_, last) = turns[turn - 1];
        crate::llm::images::text_only(&mut messages[..=last]);
        let id = new_thread_id();
        let writer = self.writer(&id)?;
        let link = self.file_of(&id)?.with_extension("branch.json");
        fs::write(&link, serde_json::to_vec(&Branch { parent: parent.into(), turn })?)?;
        if let Err(error) = writer.replace(&messages[..=last]) {
            let _ = fs::remove_file(link);
            return Err(error);
        }
        // The writer borrows the id, and removes its lock file when it goes: before the id is given away.
        drop(writer);
        Ok(id)
    }

    /// Parents precede their children. A branch outlives its parent and becomes
    /// a root if the parent expires. Listing reads only filenames and links.
    pub fn tree(&self) -> anyhow::Result<Vec<SessionNode>> {
        let mut links = BTreeMap::new();
        let entries = match fs::read_dir(&self.dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else { continue };
            if path.extension().is_none_or(|ext| ext != "jsonl") || !is_thread_id(id) || !entry.file_type()?.is_file() {
                continue;
            }
            let link = path.with_extension("branch.json");
            let branch: Option<Branch> = match fs::read(&link) {
                Ok(bytes) => Some(serde_json::from_slice(&bytes).with_context(|| format!("invalid branch for {id}"))?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            links.insert(id.to_owned(), branch);
        }

        let mut children = BTreeMap::<&str, Vec<&str>>::new();
        for (id, link) in &links {
            let parent = link.as_ref().map(|b| b.parent.as_str()).filter(|p| links.contains_key(*p)).unwrap_or("");
            children.entry(parent).or_default().push(id);
        }
        let mut nodes = Vec::with_capacity(links.len());
        let mut stack = vec![("", 0)];
        while let Some((id, depth)) = stack.pop() {
            if !id.is_empty() {
                nodes.push(SessionNode { id: id.into(), branch: links[id].clone(), depth: depth - 1 });
            }
            if let Some(next) = children.get(id) {
                stack.extend(next.iter().rev().map(|&child| (child, depth + 1)));
            }
        }
        ensure!(nodes.len() == links.len(), "cycle in conversation tree");
        Ok(nodes)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{EMPTY_RETRY, NOTICE};
    use super::*;
    use serde_json::json;
    use std::io::Write;
    use std::time::Duration;

    #[test]
    fn forks_keep_complete_tool_batches_and_leave_the_parent_unchanged() {
        let root = crate::test_temp::path("branch");
        let store = ThreadStore::at(&root);
        let first = [
            json!({"role":"system","content":"test"}),
            json!({"role":"user","content":[{"type":"text","text":"inspect this"},{"type":"image_url","image_url":{"url":"image"}}]}),
            json!({"role":"assistant","tool_calls":[{"id":"t1"}]}),
            json!({"role":"tool","tool_call_id":"t1","content":"result"}),
            json!({"role":"user","content":format!("{NOTICE}finish now")}),
            json!({"role":"assistant","content":"partial"}),
            json!({"role":"user","content":CONTINUE_RETRY}),
            json!({"role":"assistant","content":"done"}),
        ];
        store.replace("parent", &first).unwrap();
        for row in [
            json!({"role":"user","content":"second"}),
            json!({"role":"assistant","content":""}),
            json!({"role":"user","content":EMPTY_RETRY}),
            json!({"role":"assistant","content":"later"}),
            json!({"role":"user","content":"unfinished"}),
            json!({"role":"assistant","tool_calls":[{"id":"t2"}]}),
        ] {
            store.append("parent", &row).unwrap();
        }
        let file = root.join("parent.jsonl");
        fs::OpenOptions::new().append(true).open(&file).unwrap().write_all(b"{").unwrap();
        let before = fs::read(&file).unwrap();
        let turns = store.turns("parent").unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].prompt, "inspect this");
        assert_eq!(turns[0].reply, "partialdone");
        assert_eq!(turns[1].reply, "later");
        for bad in [0, 3] {
            assert!(store.fork("parent", bad).is_err());
        }
        assert!(store.fork("../escape", 1).is_err());
        let child = store.fork("parent", 1).unwrap();
        let forked = store.load(&child).unwrap();
        assert_eq!(forked[0], first[0]);
        assert!(forked[1]["content"].as_str().unwrap().starts_with("inspect this"));
        assert!(!forked[1].to_string().contains("image_url"));
        assert_eq!(forked[2..], first[2..]);
        store.append(&child, &json!({"role":"user","content":"my branch"})).unwrap();
        assert_eq!(fs::read(file).unwrap(), before);
        assert_eq!(store.tree().unwrap().len(), 2);
    }

    #[test]
    fn the_tree_survives_restart_and_children_outlive_their_parents() {
        let dir = crate::test_temp::path("tree");
        let store = ThreadStore::at(&dir);
        assert!(store.tree().unwrap().is_empty());
        store
            .replace(
                "root",
                &[
                    json!({"role":"system"}),
                    json!({"role":"user","content":"hello"}),
                    json!({"role":"assistant","content":"hi"}),
                ],
            )
            .unwrap();
        let child = store.fork("root", 1).unwrap();
        let grandchild = store.fork(&child, 1).unwrap();
        let store = ThreadStore::at(&dir);
        let nodes = store.tree().unwrap();
        assert_eq!(nodes.iter().map(|n| n.depth).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(nodes[2].branch, Some(Branch { parent: child.clone(), turn: 1 }));
        store.remove(&child);
        assert_eq!(store.turns(&grandchild).unwrap().len(), 1);
        assert!(store.tree().unwrap().iter().all(|n| n.depth == 0));
        assert!(!dir.join(format!("{child}.branch.json")).exists());
        store.prune(Duration::ZERO);
        assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
    }
}
