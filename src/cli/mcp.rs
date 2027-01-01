//! A CLI session keeps enable/disable choices, never a live server. Read the files again on each turn.

mod commands;
pub use commands::Operation;

use super::{Options, input::Connecting};
use crate::mcp::{Config, Connection, Error, Launch, Server, Target, Trust};
use anyhow::{Context, ensure};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;

impl Options {
    fn mcp_dir(&self) -> PathBuf {
        self.home().join("mcp")
    }
}

fn source_label(project: bool) -> &'static str {
    if project { ".mcp.json" } else { "mcp/mcp.toml" }
}

fn summary(connection: &Connection) -> String {
    let count = match connection.tools().len() {
        1 => tr!("1 tool", "1 個工具").to_owned(),
        n => trf!("{n} tools", "{n} 個工具"),
    };
    format!("{count} · {}", connection.version())
}

#[derive(Default)]
pub(super) struct Session {
    overrides: BTreeMap<String, bool>,
    status: BTreeMap<String, String>,
}

fn load(options: &Options) -> anyhow::Result<Config> {
    let mut config = Config::load(&options.mcp_dir().join("mcp.toml"))?;
    if options.trust_project_mcp {
        config.include_project(&options.workspace().context("No workspace for project MCP")?)?;
    }
    Ok(config)
}

fn approve(
    launch: &Launch<'_>,
    trust: &Trust,
    input: &mut Connecting<'_>,
    notes: &mut dyn Write,
) -> anyhow::Result<bool> {
    if trust.allows(launch) {
        return Ok(true);
    }
    let source = source_label(launch.project);
    let name = launch.name;
    match launch.target {
        Target::Program { program, args } => {
            writeln!(notes, "{}", trf!("? Start MCP server {name} ({source})", "? 啟動 MCP 伺服器 {name} ({source})"))?;
            writeln!(notes, "    {program:?} {args:?}")?;
            writeln!(notes, "    cwd: {:?} · env: {:?}", launch.folder, launch.variables)?;
        }
        Target::Url(url) => {
            writeln!(
                notes,
                "{}",
                trf!("? Connect to MCP server {name} ({source})", "? 連線到 MCP 伺服器 {name} ({source})")
            )?;
            writeln!(notes, "    {url} · headers: {:?}", launch.variables)?;
        }
    }
    if input.allow(notes)? {
        trust.remember(launch)?;
        return Ok(true);
    }
    Ok(false)
}

impl Session {
    fn enabled(&self, name: &str, server: &Server) -> bool {
        self.overrides.get(name).copied().unwrap_or_else(|| server.enabled())
    }

    pub fn discover(
        &mut self,
        options: &Options,
        only: Option<&str>,
        input: &mut Connecting<'_>,
        notes: &mut dyn Write,
    ) -> anyhow::Result<Vec<Connection>> {
        let config = load(options)?;
        if let Some(name) = only {
            if let Some(reason) = config.rejected().get(name) {
                return Err(Error::Invalid(reason.clone()).into());
            }
            ensure!(config.servers().contains_key(name), "Unknown MCP server");
        } else {
            // Said each turn, like a server that is away: the others are used meanwhile.
            for (name, reason) in config.rejected() {
                self.report(name, Error::Invalid(reason.clone()), None, notes)?;
            }
        }
        if config.servers().is_empty() {
            return Ok(Vec::new());
        }
        let folder = options.workspace().context("No workspace for MCP")?;
        let trust = Trust::at(options.mcp_dir().join("mcp-trust.json"));
        let mut plans = Vec::new();
        for (name, server) in config.servers() {
            if !only.map_or_else(|| self.enabled(name, server), |selected| name == selected) {
                continue;
            }
            let pending = match config.resolve(name, &folder, &|key| std::env::var(key).ok()) {
                Ok(pending) => pending,
                Err(err) => {
                    self.report(name, err, only, notes)?;
                    continue;
                }
            };
            // The home settings are the user's own. What a project asks for is the user's to allow,
            // whether it starts a program or sends a credential to an address.
            let allowed = !server.from_project() || approve(&pending.launch(), &trust, input, notes)?;
            if input.stopped {
                return Ok(Vec::new());
            }
            match allowed {
                true => plans.push((name, pending.allow())),
                false => self.report(name, Error::Denied, only, notes)?,
            }
        }
        if plans.is_empty() {
            return Ok(Vec::new());
        }
        // Prompt serially, then limit concurrent server startups. Keep config order for stable tool names.
        let results = input.wait(notes, move |cancel| {
            let mut results = Vec::new();
            let mut pending = plans.into_iter();
            while pending.len() != 0 && !cancel.is_cancelled() {
                std::thread::scope(|scope| {
                    let handles: Vec<_> = pending
                        .by_ref()
                        .take(8)
                        .map(|(name, plan)| (name, scope.spawn(move || plan.connect(cancel))))
                        .collect();
                    for (name, handle) in handles {
                        let ended = |_| Err(Error::Start("the connection worker ended".into()));
                        results.push((name, handle.join().unwrap_or_else(ended)));
                    }
                });
            }
            results
        })?;
        if input.stopped {
            return Ok(Vec::new());
        }
        let mut connections = Vec::new();
        for (name, result) in results {
            match result {
                Ok(connection) => {
                    let message = summary(&connection);
                    if only.is_none() {
                        writeln!(notes, "[MCP {name} · {message}]")?;
                    }
                    self.status.insert(name.clone(), message);
                    connections.push(connection);
                }
                Err(err) => self.report(name, err, only, notes)?,
            }
        }
        Ok(connections)
    }

    fn report(&mut self, name: &str, error: Error, only: Option<&str>, notes: &mut dyn Write) -> anyhow::Result<()> {
        self.status.insert(name.into(), error.to_string());
        if only.is_some() {
            return Err(error.into());
        }
        writeln!(notes, "[MCP {name} · {error}]")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Keyboard, Turn};
    use crate::mcp::tests::{project, settings};
    use crate::{Engine, Request, turn::engine::tests::ScriptedTransport};
    use std::{fs, sync::Arc};

    #[test]
    fn yes_does_not_allow_what_a_project_asks_for_and_one_failure_does_not_hide_other_tools() {
        let dir = crate::test_temp::case();
        let home = dir.path();
        let options = Options {
            home: Some(home.into()),
            cwd: Some(home.into()),
            yes: true,
            trust_project_mcp: true,
            ..Options::default()
        };
        fs::write(
            home.join("models.toml"),
            "[providers.test]\nbase_url='http://localhost/v1'\n[[providers.test.models]]\nid='test'\n",
        )
        .unwrap();
        fs::create_dir(home.join("mcp")).unwrap();
        // The user's own settings name a program that is not there. The project names the fixture.
        fs::write(home.join("mcp/mcp.toml"), "[servers.missing]\ncommand='wnk-does-not-exist'").unwrap();
        fs::write(home.join(".mcp.json"), project("modern")).unwrap();
        fs::create_dir_all(home.join("skills/test")).unwrap();
        fs::write(home.join("skills/test/SKILL.md"), "---\nname: test\ndescription: demo\n---\nRead me").unwrap();
        let done = r#"data: {"choices":[{"delta":{"content":"done"}}]}"#;
        let transport = Arc::new(ScriptedTransport::new(vec![done.into(), done.into(), done.into()]));
        let engine = Engine::in_folder(home).with_transport(transport.clone());
        for (round, keyboard) in [None, Some(Keyboard::replying("y")), None].into_iter().enumerate() {
            let request = Request { prompt: "go".into(), workspace: Some(home.into()), ..Default::default() };
            let turn = Turn { engine: &engine, options: &options, request, skill: None };
            let mut notes = Vec::new();
            let ended = turn.run(&mut Session::default(), keyboard.as_ref(), &mut Vec::new(), &mut notes).unwrap();
            let text = String::from_utf8(notes).unwrap();
            assert!(!ended.failed && text.contains("MCP missing") && !text.contains("example-secret"), "{text}");
            // Nobody is asked about a server of the home settings: it is only not found.
            assert!(text.contains("wnk-does-not-exist was not found"), "{text}");
            // What the project asks for is shown until it is allowed once, and allowed only at a keyboard.
            assert_eq!(text.contains("? Start MCP server demo (.mcp.json)"), round < 2, "{text}");
            assert_eq!(text.contains("MCP launch was not approved"), round == 0, "{text}");
        }
        let sent = transport.requests.lock().unwrap();
        assert!(!sent[0]["tools"].to_string().contains("demo__echo"));
        for request in &sent[1..] {
            let tools = request["tools"].to_string();
            assert!(tools.contains("demo__echo") && tools.contains("read_skill"), "{tools}");
        }
        assert!(home.join("closed").exists());
        assert!(home.join("mcp/mcp-trust.json").is_file());
        assert!(!home.join("mcp-trust.json").exists());
    }

    #[test]
    fn stop_during_discovery_does_not_start_a_model_request() {
        let dir = crate::test_temp::case();
        let home = dir.path();
        fs::create_dir(home.join("mcp")).unwrap();
        fs::write(home.join("mcp/mcp.toml"), settings("silent")).unwrap();
        let options = Options { home: Some(home.into()), cwd: Some(home.into()), ..Options::default() };
        let keyboard = Keyboard::start(&b"/status\n/stop\nnext\n"[..]);
        let mut notes = Vec::new();
        let request = Request { prompt: "go".into(), workspace: Some(home.into()), ..Default::default() };
        let engine = Engine::in_folder(home);
        let turn = Turn { engine: &engine, options: &options, request, skill: None };
        let ended = turn.run(&mut Session::default(), Some(&keyboard), &mut Vec::new(), &mut notes).unwrap();
        assert!(ended.failed && ended.session.is_none());
        assert!(String::from_utf8_lossy(&notes).contains("Stopped"));
        assert_eq!(keyboard.prompt().unwrap().as_deref(), Some("next"));
    }
}
