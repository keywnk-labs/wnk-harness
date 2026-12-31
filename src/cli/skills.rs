//! CLI trust decisions and skill selection. Rediscover before each turn.
use std::io::Write;
use std::path::Path;

use anyhow::{Context, ensure};

use super::Options;
use crate::Request;
use crate::skills::{Skills, Source};
use crate::tools::AgentTool;

fn discover(options: &Options, workspace: Option<&Path>, notes: &mut dyn Write) -> anyhow::Result<Skills> {
    let mut catalog = Skills::default();
    catalog.load(Source::Home, &options.home());
    if options.trust_project_skills {
        catalog.load(Source::Project, workspace.context("No project directory")?);
    }
    if options.shared_skills {
        catalog.load(Source::Shared, &dirs::home_dir().context("No user home directory")?);
    }
    for warning in catalog.warnings() {
        writeln!(notes, "{}", trf!("Warning: {warning}", "警告：{warning}"))?;
    }
    Ok(catalog)
}

pub(super) fn list(options: &Options, notes: &mut dyn Write) -> anyhow::Result<String> {
    let cwd = options.cwd.clone().or_else(|| std::env::current_dir().ok());
    let catalog = discover(options, cwd.as_deref(), notes)?;
    let mut rows = catalog
        .iter()
        .map(|s| format!("{} [{}] · {}", s.name(), s.source().label(), s.description()))
        .collect::<Vec<_>>();
    if rows.is_empty() {
        rows.push(tr!("No skills found.", "找不到技能。").into());
    }
    if !options.trust_project_skills {
        rows.push(
            tr!(
                "Project skills disabled. Use --trust-project-skills for a trusted checkout.",
                "未啟用專案技能。如信任此專案，請加上 --trust-project-skills。"
            )
            .into(),
        );
    }
    Ok(rows.join("\n"))
}

pub(super) fn invocation(args: &str) -> anyhow::Result<(&str, &str)> {
    let usage = tr!("/skill <name> <task>", "/skill <名稱> <任務>");
    let (name, task) = args.trim().split_once(char::is_whitespace).context(usage)?;
    ensure!(!task.trim().is_empty(), usage);
    Ok((name, task.trim()))
}

pub(super) struct Selection<'a> {
    pub options: &'a Options,
    pub extra: Option<String>,
}

impl Selection<'_> {
    pub fn prepare(self, request: &mut Request, notes: &mut dyn Write) -> anyhow::Result<Vec<Box<dyn AgentTool>>> {
        let catalog = discover(self.options, request.workspace.as_deref(), notes)?;
        let mut selected = self.options.skills.clone();
        selected.extend(self.extra);
        let tools = catalog.prepare(request, &selected)?;
        if !selected.is_empty() {
            let names = selected.join(", ");
            writeln!(notes, "{}", trf!("[Skills: {names}]", "[技能：{names}]"))?;
        }
        Ok(tools)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::cli::{Asking, Turn, parse, run};
    use crate::turn::engine::tests::ScriptedTransport;
    use std::fs;
    use std::sync::Arc;

    fn fixture() -> Options {
        let home = crate::test_temp::path("home");
        let cwd = crate::test_temp::path("work");
        for (dir, name) in [(home.join("skills"), "review"), (cwd.join(".agents/skills"), "local")] {
            let path = dir.join(name);
            fs::create_dir_all(&path).unwrap();
            fs::write(
                path.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: Check tests\n---\nPrivate {name} body"),
            )
            .unwrap();
        }
        Options { home: Some(home), cwd: Some(cwd), ..Default::default() }
    }

    #[test]
    fn listing_never_contacts_a_model_and_project_trust_is_explicit() {
        let opts = fixture();
        let home = opts.home();
        let cwd = opts.cwd.unwrap();
        let args = ["--home", home.to_str().unwrap(), "-C", cwd.to_str().unwrap(), "--skills"];
        let list = |extra: &[&str]| {
            let cmd = parse(args.iter().chain(extra).map(|s| s.to_string())).unwrap();
            let mut out = Vec::new();
            assert_eq!(run(cmd, false, &mut &b""[..], &mut out, &mut Vec::new()).unwrap(), 0);
            String::from_utf8(out).unwrap()
        };
        assert!(list(&[]).contains("review [home]"));
        assert!(!list(&["--yes"]).contains("local [project]"));
        assert!(list(&["--trust-project-skills"]).contains("local [project]"));
        assert!(!list(&[]).contains("Private"));
        assert!(parse(["--skills", "--usage"].map(String::from)).is_err());
        let cmd = parse(["--skill", "one", "--skill", "two", "hello"].map(String::from)).unwrap();
        assert_eq!(cmd.options.skills, ["one", "two"]);
        assert_eq!(invocation(" review   inspect tests ").unwrap(), ("review", "inspect tests"));
        assert!(invocation("review").is_err());
    }

    #[test]
    fn selected_instructions_are_turn_local_and_read_tools_require_approval() {
        let opts = fixture();
        let home = opts.home();
        fs::write(
            home.join("models.toml"),
            "[providers.test]\nbase_url='http://localhost/v1'\n[[providers.test.models]]\nid='chat'\n",
        )
        .unwrap();
        let call = r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"read","function":{"name":"read_skill","arguments":"{\"name\":\"review\"}"}}]}}]}"#;
        let done = r#"data: {"choices":[{"delta":{"content":"done"}}]}"#;
        let transport =
            Arc::new(ScriptedTransport::new(vec![done.into(), call.into(), done.into(), call.into(), done.into()]));
        let engine = Engine::in_folder(&home).with_transport(transport.clone());
        let turn = |resume, extra: Option<&str>, asking| {
            let selection = Selection { options: &opts, extra: extra.map(str::to_owned) };
            let request = Request { prompt: "go".into(), resume, workspace: opts.cwd.clone(), ..Default::default() };
            let turn = Turn { engine: &engine, request, thinking: false, home: Some(&home), skills: Some(selection) };
            let mut notes = Vec::new();
            let ended = turn.run(asking, &mut Vec::new(), &mut notes).unwrap();
            (ended, String::from_utf8(notes).unwrap())
        };
        assert!(turn(None, Some("local"), Asking::Yes).0.failed);
        assert!(transport.requests.lock().unwrap().is_empty());
        let id = turn(None, Some("review"), Asking::Nobody).0.session.unwrap();
        assert!(!serde_json::to_string(&engine.threads().load(&id).unwrap()).unwrap().contains("Private"));
        let (_, notes) = turn(Some(id.clone()), None, Asking::Nobody);
        assert!(notes.contains("refused"));
        turn(Some(id), None, Asking::Yes);
        let requests = transport.requests.lock().unwrap();
        assert!(requests[0]["messages"][0]["content"].as_str().unwrap().contains("Private review body"));
        assert!(requests[0]["tools"].to_string().contains("read_skill_file"));
        assert!(!requests[1]["messages"].to_string().contains("Private"));
        assert!(!requests[2]["messages"].to_string().contains("Private"));
        assert!(requests[4]["messages"].to_string().contains("Private review body"));
    }
}
