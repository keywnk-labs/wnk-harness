//! Read numbered lines, write a complete file, or change one or more exact blocks.

use std::fs;
use std::io::Read;
use std::path::Path;

use serde_json::{Value, json};

use super::tool::{
    AgentTool, OUTPUT_CHAR_CAP, PREVIEW_MAX_CHARS, ToolContext, ToolOutcome, ToolPlan, preview_lines, resolve_path,
    str_arg,
};
use crate::Action;
use crate::util::{cut, short_path};

/// Default and maximum number of lines `read` returns in one call.
const READ_DEFAULT_LINES: usize = 200;
const READ_MAX_LINES: usize = 500;
/// Maximum characters kept on a single line so minified files cannot blow up
/// a local model's context window.
const READ_LINE_MAX_CHARS: usize = 2_000;
/// The largest file `read` takes: one beyond it is looked into with `shell`.
pub(super) const READ_MAX_BYTES: u64 = 8 * 1024 * 1024;

pub(super) struct ReadTool;

/// The returned lines can be fewer than requested when the byte limit applies.
pub(crate) fn read_lines(output: &str) -> impl Iterator<Item = (usize, &str)> {
    output.lines().map_while(|line| {
        let (number, text) = line.split_once(": ")?;
        Some((number.parse().ok()?, text))
    })
}

impl AgentTool for ReadTool {
    fn parallel_read(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "read"
    }

    fn description(&self) -> &str {
        "Read UTF-8 text from a file with 1-based line numbers. Use offset and limit to inspect large files in chunks."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "File path (relative to workspace or absolute)." },
                "offset": { "type": "integer", "description": "1-based line number to start reading from (default 1)." },
                "limit": { "type": "integer", "description": "Maximum number of lines to read (default 200, max 500)." }
            },
            "required": ["path"]
        })
    }

    fn describe(&self, args: &Value, workspace: &Path) -> ToolPlan {
        let raw = str_arg(args, "path");
        let path = resolve_path(raw, workspace);
        let short = short_path(&path.to_string_lossy(), Some(workspace));
        ToolPlan {
            summary: format!("Read {short}"),
            detail: path.display().to_string(),
            action: Action::Read(vec![path]),
        }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext<'_>) -> ToolOutcome {
        self.read(args, ctx, &mut |_| None)
    }

    fn execute_with(
        &self,
        args: &Value,
        ctx: &ToolContext<'_>,
        host: &mut dyn FnMut(super::ToolEvent) -> Option<String>,
    ) -> (ToolOutcome, Option<Vec<u8>>) {
        (self.read(args, ctx, host), None)
    }
}

impl ReadTool {
    fn read(
        &self,
        args: &Value,
        ctx: &ToolContext<'_>,
        host: &mut dyn FnMut(super::ToolEvent) -> Option<String>,
    ) -> ToolOutcome {
        let raw = str_arg(args, "path");
        if raw.trim().is_empty() {
            return ToolOutcome::failed("Error: `path` is required.");
        }
        let path = resolve_path(raw, ctx.workspace);
        let text = match read_text(&path) {
            Ok(text) => text,
            Err(why) => return ToolOutcome::failed(why),
        };
        let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .map_or(READ_DEFAULT_LINES, |n| (n as usize).clamp(1, READ_MAX_LINES));

        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        if total == 0 || offset <= total {
            use sha2::Digest;
            host(super::ToolEvent::FileRead { path, digest: sha2::Sha256::digest(text.as_bytes()).into() });
        }
        if total == 0 {
            return ToolOutcome { output: "(empty file)".into(), failed: false };
        }
        if offset > total {
            return ToolOutcome::failed(format!("Offset {offset} is past the end of the file ({total} lines)."));
        }
        let start = offset - 1;
        let end = (start + limit).min(total);
        let mut out = String::new();
        let mut shown_end = start;
        for (ix, line) in lines[start..end].iter().enumerate() {
            let line_no = start + ix + 1;
            let trimmed_line = if line.chars().count() > READ_LINE_MAX_CHARS {
                let prefix: String = line.chars().take(READ_LINE_MAX_CHARS).collect();
                format!("{prefix}…")
            } else {
                (*line).to_string()
            };
            let formatted = format!("{line_no}: {trimmed_line}\n");
            if !out.is_empty() && out.len() + formatted.len() > OUTPUT_CHAR_CAP {
                break;
            }
            out.push_str(&formatted);
            shown_end = line_no;
        }
        if shown_end < total {
            out.push_str(&format!(
                "\n[Showing lines {offset}-{shown_end} of {total}. Next offset={} if needed.]",
                shown_end + 1
            ));
        }
        ToolOutcome { output: out.trim_end().to_string(), failed: false }
    }
}

/// The text of the file at `path`, or what the model is told instead.
pub(super) fn read_text(path: &Path) -> Result<String, String> {
    let failed = |error: std::io::Error| format!("Error reading {}: {error}", path.display());
    let file = fs::File::open(path).map_err(failed)?;
    let size = file.metadata().map_err(failed)?.len();
    let mut bytes = Vec::new();
    // Bounded by what is read, not by the size it reports: a device or a growing file reports none.
    file.take(READ_MAX_BYTES + 1).read_to_end(&mut bytes).map_err(failed)?;
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Err(format!("Binary file ({size} bytes); cannot read as text."));
    }
    if bytes.len() as u64 > READ_MAX_BYTES {
        return Err(format!(
            "File too large to read ({size} bytes, limit {READ_MAX_BYTES}). Search it or print a part of it with `shell`."
        ));
    }
    String::from_utf8(bytes).map_err(|_| format!("Error reading {}: not valid UTF-8", path.display()))
}

pub(super) struct WriteTool;

impl AgentTool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn description(&self) -> &str {
        "Create a new file or overwrite an existing file with UTF-8 content, creating parent folders if needed."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "File path (relative to workspace or absolute)." },
                "content": { "type": "string", "description": "Full file content to write." }
            },
            "required": ["path", "content"]
        })
    }

    fn describe(&self, args: &Value, workspace: &Path) -> ToolPlan {
        let raw = str_arg(args, "path");
        let content = str_arg(args, "content");
        let path = resolve_path(raw, workspace);
        let short = short_path(&path.to_string_lossy(), Some(workspace));
        let detail = format!("{}\n\n{}", path.display(), preview_lines(content));
        ToolPlan { summary: format!("Write {short}"), detail, action: Action::Write(vec![path]) }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext<'_>) -> ToolOutcome {
        let raw = str_arg(args, "path");
        if raw.trim().is_empty() {
            return ToolOutcome::failed("Error: `path` is required.");
        }
        let Some(content) = args.get("content").and_then(Value::as_str) else {
            return ToolOutcome::failed("Error: `content` string is required.");
        };
        let path = resolve_path(raw, ctx.workspace);
        if let Some(parent) = path.parent()
            && let Err(error) = fs::create_dir_all(parent)
        {
            return ToolOutcome::failed(format!("Error creating directory {}: {error}", parent.display()));
        }
        match ctx.write(&path, content) {
            Ok(()) => {
                let lines = content.lines().count();
                let short = short_path(&path.to_string_lossy(), Some(ctx.workspace));
                ToolOutcome {
                    output: format!("Wrote {lines} lines ({} bytes) to {short}.", content.len()),
                    failed: false,
                }
            }
            Err(error) => ToolOutcome::failed(format!("Error writing {}: {error}", path.display())),
        }
    }
}

pub(super) enum Change {
    Edit,
    Patch,
}

impl Change {
    fn edits<'a>(&self, args: &'a Value) -> &'a [Value] {
        match self {
            Self::Edit => std::slice::from_ref(args),
            Self::Patch => args["edits"].as_array().map_or(&[], Vec::as_slice),
        }
    }
}

impl AgentTool for Change {
    fn name(&self) -> &str {
        match self {
            Self::Edit => "edit",
            Self::Patch => "patch",
        }
    }

    fn description(&self) -> &str {
        match self {
            Self::Edit => "Replace one unique exact block in a file. Read it first.",
            Self::Patch => {
                "Replace multiple non-overlapping unique blocks in one file. All must match the original file before any write."
            }
        }
    }

    fn parameters(&self) -> Value {
        let mut edit = json!({"type":"object","properties":{"old_text":{"type":"string","minLength":1},"new_text":{"type":"string"}},"required":["old_text","new_text"]});
        if matches!(self, Self::Edit) {
            edit["properties"]["path"] = json!({"type":"string"});
            edit["required"] = json!(["path", "old_text", "new_text"]);
            edit
        } else {
            json!({"type":"object","properties":{"path":{"type":"string"},"edits":{"type":"array","items":edit,"minItems":1,"maxItems":64}},"required":["path","edits"]})
        }
    }

    fn describe(&self, args: &Value, workspace: &Path) -> ToolPlan {
        let path = resolve_path(str_arg(args, "path"), workspace);
        let short = short_path(&path.to_string_lossy(), Some(workspace));
        let edits = self.edits(args);
        let summary = match self {
            Self::Edit => format!("Edit {short}"),
            Self::Patch => format!("Patch {short} ({} edits)", edits.len()),
        };
        let mut detail = format!("{}\n", path.display());
        for edit in edits {
            detail.push_str(&format!("\n- {}\n+ {}\n", str_arg(edit, "old_text"), str_arg(edit, "new_text")));
            if detail.len() > PREVIEW_MAX_CHARS {
                break;
            }
        }
        ToolPlan { summary, detail: cut(&detail, PREVIEW_MAX_CHARS), action: Action::Write(vec![path]) }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext<'_>) -> ToolOutcome {
        let raw = str_arg(args, "path");
        if raw.trim().is_empty() {
            return ToolOutcome::failed("Error: path is required.");
        }
        let path = resolve_path(raw, ctx.workspace);
        let short = short_path(&path.to_string_lossy(), Some(ctx.workspace));
        let existing = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => return ToolOutcome::failed(format!("Error reading {short}: {error}")),
        };
        let updated = match apply_edits(existing, self.edits(args)) {
            Ok(text) => text,
            Err(error) => return ToolOutcome::failed(format!("Error editing {short}: {error}")),
        };
        match ctx.write(&path, &updated) {
            Ok(()) => ToolOutcome { output: format!("Edited {short}."), failed: false },
            Err(error) => ToolOutcome::failed(format!("Error writing {short}: {error}")),
        }
    }
}

fn apply_edits(mut text: String, edits: &[Value]) -> anyhow::Result<String> {
    use anyhow::{Context, ensure};
    ensure!((1..=64).contains(&edits.len()), "Expected 1 to 64 edits.");
    let crlf = text.contains("\r\n");
    let mut changes = Vec::with_capacity(edits.len());
    for (i, edit) in edits.iter().enumerate() {
        let n = i + 1;
        let mut old = edit["old_text"].as_str().context("old_text string is required.")?.to_string();
        let mut new = edit["new_text"].as_str().context("new_text string is required.")?.to_string();
        ensure!(!old.is_empty(), "Edit {n}: old_text must not be empty.");
        if crlf {
            old = old.replace("\r\n", "\n").replace('\n', "\r\n");
            new = new.replace("\r\n", "\n").replace('\n', "\r\n");
        }
        let start =
            text.find(&old).with_context(|| format!("Edit {n}: old_text not found. Read the current file first."))?;
        ensure!(
            text.rfind(&old) == Some(start),
            "Edit {n}: old_text matched {} places. Include more surrounding context.",
            text.matches(&old).count().max(2)
        );
        changes.push((start..start + old.len(), new));
    }
    changes.sort_unstable_by_key(|(range, _)| range.start);
    ensure!(changes.windows(2).all(|pair| pair[0].0.end <= pair[1].0.start), "Overlapping edits.");
    for (range, replacement) in changes.into_iter().rev() {
        text.replace_range(range, &replacement);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::Cancel;

    #[test]
    fn patches_validate_the_original_file_before_a_single_write() {
        let root = crate::test_temp::path("agent-patch");
        fs::create_dir_all(&root).unwrap();
        let file = root.join("a");
        let ctx = ToolContext { workspace: &root, temp_dir: None, cancel: &Cancel::new(), writer: None };
        let original = "one\r\ntwo\r\nthree";
        fs::write(&file, original).unwrap();
        let patch = |old| json!({"path":"a","edits":[{"old_text":"three","new_text":"one"},{"old_text":old,"new_text":"3\n4"}]});
        for bad in ["absent", "two\nthree", ""] {
            assert!(Change::Patch.execute(&patch(bad), &ctx).failed);
            assert_eq!(fs::read_to_string(&file).unwrap(), original);
        }
        let args = patch("one");
        assert_eq!(Change::Patch.describe(&args, &root).action, Action::Write(vec![resolve_path("a", &root)]));
        assert!(!Change::Patch.execute(&args, &ctx).failed);
        assert_eq!(fs::read_to_string(&file).unwrap(), "3\r\n4\r\ntwo\r\none");
    }
    #[test]
    fn read_write_and_edit_work_and_handle_crlf_and_bounds() {
        let dir = crate::test_temp::path("agent-files");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cancel = Cancel::new();
        let ctx = ToolContext { workspace: &dir, temp_dir: None, cancel: &cancel, writer: None };

        // Write a CRLF file and edit it using LF strings.
        let write_out = WriteTool.execute(
            &json!({"path": "sub/hello.rs", "content": "fn a() {\r\n    1\r\n}\r\nfn b() {\r\n    2\r\n}\r\n"}),
            &ctx,
        );
        assert!(!write_out.failed, "{write_out:?}");

        let edit_out = Change::Edit.execute(
            &json!({"path": "sub/hello.rs", "old_text": "fn a() {\n    1\n}", "new_text": "fn a() {\n    42\n}"}),
            &ctx,
        );
        assert!(!edit_out.failed, "{edit_out:?}");
        let raw = fs::read_to_string(dir.join("sub/hello.rs")).unwrap();
        assert!(raw.contains("42\r\n"), "preserved CRLF: {raw:?}");

        // Ambiguous edit is refused without modifying the file.
        let dup_edit =
            Change::Edit.execute(&json!({"path": "sub/hello.rs", "old_text": "fn ", "new_text": "pub fn "}), &ctx);
        assert!(dup_edit.failed && dup_edit.output.contains("matched 2 places"), "{dup_edit:?}");

        // Read with offset and limit.
        let read_out = ReadTool.execute(&json!({"path": "sub/hello.rs", "offset": 1, "limit": 3}), &ctx);
        assert!(!read_out.failed);
        assert!(read_out.output.contains("2:     42") && read_out.output.contains("offset=4"), "{}", read_out.output);
    }
}
