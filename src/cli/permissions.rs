//! The terminal's policy. Embedded hosts still decide each Approval themselves.
use std::path::{Path, PathBuf};

use crate::{Action, Approval, tools::resolve_path};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    Default,
    ReadOnly,
    Plan,
    AutoEdit,
}

impl Mode {
    pub(super) fn parse(name: &str) -> Result<Self, String> {
        match name {
            "default" => Ok(Self::Default),
            "read-only" => Ok(Self::ReadOnly),
            "plan" => Ok(Self::Plan),
            "auto-edit" => Ok(Self::AutoEdit),
            _ => Err("expected default, read-only, plan or auto-edit".into()),
        }
    }

    pub(super) fn restricted(self) -> bool {
        matches!(self, Self::ReadOnly | Self::Plan)
    }

    /// Why a run with `options` cannot be in this mode. Where the run starts and where the mode
    /// changes both ask here, so that they refuse the same.
    pub(super) fn conflict(self, options: &super::Options) -> Option<&'static str> {
        if options.yes && self != Self::Default {
            Some("--yes cannot be combined with a restricted or auto-edit mode")
        } else if self.restricted() && (options.hooks.is_some() || options.allow_subagent_edits) {
            Some("this mode cannot be combined with --hooks or --allow-subagent-edits")
        } else {
            None
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::AutoEdit => "auto-edit",
            Self::ReadOnly => "read-only",
            Self::Plan => "plan",
        }
    }
}

/// A remembered grant never covers a different command or another file. MCP
/// arguments can change without changing Action::Tool, so those are always one-off.
#[derive(Default)]
pub(super) struct Grants(Vec<(String, Action)>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Decision {
    Allow,
    Deny,
    Ask { remember: bool },
}

pub(super) struct Policy {
    mode: Mode,
    root: Option<PathBuf>,
    home: PathBuf,
    yes: bool,
}

fn absolute(path: &Path) -> Option<PathBuf> {
    std::path::absolute(path).ok().map(|dir| resolve_path(".", &dir))
}

impl Policy {
    pub fn new(options: &super::Options, mode: Mode, workspace: Option<&Path>) -> Self {
        let home = options.home();
        Self { mode, root: workspace.and_then(absolute), home: absolute(&home).unwrap_or(home), yes: options.yes }
    }

    // Use the resolved action, never the model's spelling of a path. A link
    // with a missing target cannot be resolved, and must not get a free write.
    fn ordinary(&self, path: &Path) -> bool {
        let Some(root) = &self.root else { return false };
        let Ok(relative) = path.strip_prefix(root) else { return false };
        if self.home.starts_with(root) && path.starts_with(&self.home) {
            return false;
        }
        let mut cursor = root.clone();
        for component in relative.iter() {
            let Some(name) = component.to_str() else { return false };
            if name.starts_with('.')
                || name.contains(':')
                || name.ends_with([' ', '.'])
                || crate::tools::sensitive_file(name)
            {
                return false;
            }
            cursor.push(component);
            match std::fs::symlink_metadata(&cursor) {
                Ok(meta) if meta.is_dir() || meta.is_file() => {
                    #[cfg(windows)]
                    {
                        use std::os::windows::fs::MetadataExt;
                        // Junctions are reparse points too.
                        if meta.file_attributes() & 0x400 != 0 {
                            return false;
                        }
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return false,
            }
        }
        true
    }

    pub fn decide(&self, ask: &Approval, grants: &Grants) -> Decision {
        use Decision::*;
        if ask.is_plan_update() || !self.mode.restricted() && (self.yes || ask.is_tool_search()) {
            return Allow;
        }
        let ordinary = |paths: &[PathBuf]| !paths.is_empty() && paths.iter().all(|p| self.ordinary(p));
        let remember = match (&ask.action, ask.tool.as_str()) {
            (Action::Read(paths), "read" | "list" | "search" | "repo_map") if ordinary(paths) => return Allow,
            (Action::Read(_), "subagent") => false,
            (Action::Tool { source, .. }, _) if source == "wnk-harness/skills" => false,
            _ if self.mode.restricted() => return Deny,
            (Action::Write(paths), "write" | "edit" | "patch") if ordinary(paths) => {
                if self.mode == Mode::AutoEdit {
                    return Allow;
                }
                true
            }
            (Action::Run(command), "shell") => !command.is_empty() && *command == ask.detail,
            _ => false,
        };
        if remember && grants.0.iter().any(|(tool, action)| *tool == ask.tool && *action == ask.action) {
            Allow
        } else {
            Ask { remember }
        }
    }
}

impl Grants {
    pub fn remember(&mut self, ask: &Approval) {
        self.0.push((ask.tool.clone(), ask.action.clone()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Keyboard, Options, Session, Turn, parse};
    use crate::turn::engine::tests::{answer, scripted, tool};
    use serde_json::json;

    #[test]
    fn typed_grants_cover_one_action_and_end_with_the_session() {
        let mut grants = Grants::default();
        let project = crate::test_temp::case();
        let root = project.path();
        let policy = |mode| Policy::new(&Options::default(), mode, Some(root));
        let approval = |tool: &str, action| Approval {
            id: "1".into(),
            tool: tool.into(),
            summary: String::new(),
            detail: "cargo test".into(),
            action,
        };
        let read = approval("read", Action::Read(vec![root.join("main.rs")]));
        let write = approval("write", Action::Write(vec![root.join("main.rs")]));
        let shell = approval("shell", Action::Run("cargo test".into()));
        let mcp = approval("docs__read", Action::Tool { source: "docs".into(), name: "read".into() });
        for mode in [Mode::Default, Mode::ReadOnly, Mode::AutoEdit] {
            assert_eq!(policy(mode).decide(&read, &grants), Decision::Allow);
        }
        assert_eq!(policy(Mode::AutoEdit).decide(&write, &grants), Decision::Allow);
        // The hooks of the run are trusted: a mode allows the same with them.
        let hooked = Options { hooks: Some("hooks.toml".into()), ..Default::default() };
        assert_eq!(Policy::new(&hooked, Mode::AutoEdit, Some(root)).decide(&write, &grants), Decision::Allow);
        assert_eq!(policy(Mode::AutoEdit).decide(&shell, &grants), Decision::Ask { remember: true });
        assert_eq!(policy(Mode::AutoEdit).decide(&mcp, &grants), Decision::Ask { remember: false });
        for ask in [&write, &shell, &mcp] {
            grants.remember(ask);
            assert_eq!(policy(Mode::ReadOnly).decide(ask, &grants), Decision::Deny);
        }
        assert_eq!(policy(Mode::Default).decide(&shell, &grants), Decision::Allow);
        let changed = approval("shell", Action::Run("cargo test && cargo run".into()));
        assert_eq!(policy(Mode::Default).decide(&changed, &grants), Decision::Ask { remember: false });
        let fresh = Grants::default();
        assert_eq!(policy(Mode::Default).decide(&shell, &fresh), Decision::Ask { remember: true });
        for path in
            [root.join(".env"), root.join(".git/config"), root.join("cert.pem"), root.parent().unwrap().join("outside")]
        {
            let ask = approval("write", Action::Write(vec![path]));
            assert_eq!(policy(Mode::AutoEdit).decide(&ask, &grants), Decision::Ask { remember: false });
        }
    }

    #[test]
    fn allow_for_session_reuses_only_the_exact_file_grant() {
        let mut session = Session::default();
        let streams = ["one", "two", "three"].into_iter().zip(["a", "a", "b"]).flat_map(|(text, path)| {
            [tool("write", json!({"path":path,"content":text})), answer(json!({"content":"done"}), "stop")]
        });
        let (engine, _, request) = scripted(streams.collect());
        let work = request.workspace.clone().unwrap();
        let options = Options { home: Some(work.join(".home")), ..Default::default() };
        for keyboard in [Some(Keyboard::replying("a")), None, None] {
            let turn = Turn { engine: &engine, options: &options, request: request.clone(), skill: None };
            let ended = turn.run(&mut session, keyboard.as_ref(), &mut Vec::new(), &mut Vec::new()).unwrap();
            assert!(!ended.failed);
        }
        assert_eq!(std::fs::read_to_string(work.join("a")).unwrap(), "two");
        assert!(!work.join("b").exists());
    }

    #[test]
    fn read_only_omits_writers_shell_and_servers_even_when_a_model_invents_a_call() {
        for arg in ["--yes", "--allow-subagent-edits", "--rollback", "--mcp-tools", "--hooks hooks.toml"] {
            assert!(parse(format!("--mode read-only {arg}").split_whitespace().map(String::from)).is_err());
        }
        // What a run cannot start with, it cannot change to either.
        for options in [
            Options { yes: true, ..Default::default() },
            Options { hooks: Some("hooks.toml".into()), ..Default::default() },
            Options { allow_subagent_edits: true, ..Default::default() },
        ] {
            assert!(Session::default().change_mode(Mode::ReadOnly, &options).is_err());
            assert_eq!(Session::default().change_mode(Mode::AutoEdit, &options).is_err(), options.yes);
        }
        let (engine, transport, request) = scripted(vec![
            tool("write", json!({"path":"never","content":"oops"})),
            answer(json!({"content":"done"}), "stop"),
        ]);
        let work = request.workspace.clone().unwrap();
        let home = work.join(".home");
        std::fs::create_dir_all(home.join("mcp")).unwrap();
        std::fs::write(home.join("mcp/mcp.toml"), "INVALID").unwrap();
        let options = Options { home: Some(home), mode: Mode::ReadOnly, ..Default::default() };
        let turn = Turn { engine: &engine, options: &options, request, skill: None };
        let mut notes = Vec::new();
        let ended = turn.run(&mut Session::default(), None, &mut Vec::new(), &mut notes).unwrap();
        assert!(!ended.failed && !work.join("never").exists());
        assert!(!String::from_utf8_lossy(&notes).contains("MCP"));
        let sent = transport.requests.lock().unwrap();
        assert!(
            sent[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|t| matches!(t["function"]["name"].as_str(), Some("list" | "search" | "read")))
        );
    }
}
