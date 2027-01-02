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
        if self.yes && !self.mode.restricted() {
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

#[derive(Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum Effect {
    Allow,
    Ask,
    Deny,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    effect: Effect,
    tool: String,
    path: Option<String>,
    command: Option<String>,
    source: Option<String>,
    name: Option<String>,
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    rules: Vec<Rule>,
}

#[derive(Default)]
pub(super) struct Rules(Vec<(Rule, Option<globset::GlobMatcher>)>);

impl Rules {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let config: Config = toml::from_str(&std::fs::read_to_string(path)?)?;
        let mut rules = Vec::new();
        for rule in config.rules {
            let filters = [rule.path.is_some(), rule.command.is_some(), rule.source.is_some() || rule.name.is_some()];
            anyhow::ensure!(
                !rule.tool.trim().is_empty() && filters.into_iter().filter(|x| *x).count() <= 1,
                "Each rule needs a tool and at most one kind of selector"
            );
            let matcher = rule
                .path
                .as_deref()
                .map(|p| {
                    globset::GlobBuilder::new(p)
                        .case_insensitive(cfg!(windows))
                        .literal_separator(true)
                        .build()
                        .map(|g| g.compile_matcher())
                })
                .transpose()?;
            rules.push((rule, matcher))
        }
        Ok(Self(rules))
    }

    pub fn decide(&self, policy: &Policy, ask: &Approval, grants: &Grants) -> Decision {
        let fallback = policy.decide(ask, grants);
        if fallback == Decision::Deny {
            return fallback;
        }
        let found: Vec<Effect> = self
            .0
            .iter()
            .filter_map(|(rule, matcher)| {
                if rule.tool != "*" && rule.tool != ask.tool {
                    return None;
                }
                if let Some(pattern) = matcher {
                    let (Action::Read(paths) | Action::Write(paths)) = &ask.action else { return None };
                    let root = policy.root.as_ref()?;
                    let matches = |p: &PathBuf| p.strip_prefix(root).is_ok_and(|s| pattern.is_match(s));
                    if paths.is_empty()
                        || !match rule.effect {
                            Effect::Allow => paths.iter().all(matches),
                            _ => paths.iter().any(matches),
                        }
                    {
                        return None;
                    }
                }
                if let Some(exact) = &rule.command
                    && !matches!(&ask.action,Action::Run(cmd) if cmd==exact)
                {
                    return None;
                }
                if rule.source.is_some() || rule.name.is_some() {
                    let Action::Tool { source, name } = &ask.action else { return None };
                    if rule.source.as_ref().is_some_and(|s| s != source)
                        || rule.name.as_ref().is_some_and(|n| n != name)
                    {
                        return None;
                    }
                }
                Some(rule.effect)
            })
            .collect();
        // Of the rules that apply the strictest decides: a deny before an ask, an ask before an allow.
        if found.contains(&Effect::Deny) {
            Decision::Deny
        } else if found.contains(&Effect::Ask) {
            Decision::Ask { remember: false }
        } else if found.contains(&Effect::Allow) {
            Decision::Allow
        } else {
            fallback
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Keyboard, Options, Session, Turn, parse};
    use crate::turn::engine::tests::{answer, scripted, tool};
    use serde_json::json;

    #[test]
    fn explicit_rules_beat_auto_approval_and_cannot_expand_read_only() {
        let project = crate::test_temp::case();
        let path = project.path().join("rules.toml");
        std::fs::write(
            &path,
            r#"
[[rules]]
effect="allow"
tool="write"
path="src/**"
[[rules]]
effect="ask"
tool="write"
path="**/*.toml"
[[rules]]
effect="deny"
tool="*"
path="src/private/**"
[[rules]]
effect="allow"
tool="shell"
command="cargo test"
"#,
        )
        .unwrap();
        let rules = Rules::load(&path).unwrap();
        let decide = |mode, yes, tool: &str, action| {
            let policy = Policy::new(&Options { yes, ..Default::default() }, mode, Some(project.path()));
            rules.decide(
                &policy,
                &Approval { id: "id".into(), tool: tool.into(), action, summary: String::new(), detail: String::new() },
                &Grants::default(),
            )
        };
        let write = |p: &str| Action::Write(vec![resolve_path(p, project.path())]);
        assert_eq!(decide(Mode::Default, false, "write", write("src/main.rs")), Decision::Allow);
        assert_eq!(decide(Mode::ReadOnly, false, "write", write("src/main.rs")), Decision::Deny);
        assert_eq!(decide(Mode::Default, true, "write", write("src/a.toml")), Decision::Ask { remember: false });
        assert_eq!(decide(Mode::Default, true, "write", write("src/private/a.toml")), Decision::Deny);
        assert_eq!(decide(Mode::Default, false, "shell", Action::Run("cargo test".into())), Decision::Allow);
        assert_ne!(
            decide(Mode::Default, false, "shell", Action::Run("cargo test; echo surprise".into())),
            Decision::Allow
        );
    }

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
        let ended = turn.run(&mut Session::new(Mode::ReadOnly), None, &mut Vec::new(), &mut notes).unwrap();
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
