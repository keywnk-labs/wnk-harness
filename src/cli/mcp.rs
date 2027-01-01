//! A CLI session keeps the enable/disable choices and the servers that are connected. The files
//! are read again on each turn: a server whose settings are as before goes on, with what it
//! holds in its process, and one whose settings changed is connected anew.

mod commands;
pub use commands::Operation;

use super::{Options, input::Steering};
use crate::mcp::{Authorized, Config, Connection, Error, Launch, Server, Target, Trust};
use anyhow::{Context, ensure};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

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
    credentials: BTreeMap<String, crate::mcp::oauth::Credentials>,
    overrides: BTreeMap<String, bool>,
    status: BTreeMap<String, String>,
    /// The servers that are connected, by name.
    live: BTreeMap<String, Arc<Connection>>,
}

impl Drop for Session {
    /// The programs it started are gone when it is, whoever still holds a tool of theirs.
    fn drop(&mut self) {
        self.close();
    }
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
    trust: &mut Trust,
    input: &mut Steering<'_>,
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
        input: &mut Steering<'_>,
        notes: &mut dyn Write,
    ) -> anyhow::Result<Vec<Arc<Connection>>> {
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
            self.keep(only, &[]);
            return Ok(Vec::new());
        }
        let folder = options.workspace().context("No workspace for MCP")?;
        let mut trust = Trust::at(options.mcp_dir().join("mcp-trust.json"));
        let mut wanted = Vec::new();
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
            let allowed = !server.from_project() || approve(&pending.launch(), &mut trust, input, notes)?;
            if input.stopped {
                return Ok(Vec::new());
            }
            match allowed {
                true => {
                    let mut plan = pending.allow();
                    if let Some(credentials) = self.credentials.get(name)
                        && let Err(error) = input.wait(notes, |cancel| {
                            crate::mcp::oauth::wait(cancel, 30, credentials.authorize(&mut plan))
                        })?
                    {
                        self.report(name, error, only, notes)?;
                        continue;
                    }
                    wanted.push((name, plan));
                }
                false => self.report(name, Error::Denied, only, notes)?,
            }
        }
        self.keep(only, &wanted);
        // One that is connected as its settings say now goes on. The others connect together,
        // after the questions. Config order is kept for stable tool names.
        let (mut found, mut names, mut plans) = (Vec::new(), Vec::new(), Vec::new());
        for (name, plan) in wanted {
            match self.live.get(name).filter(|connection| connection.is_open() && connection.serves(&plan)) {
                Some(connection) => {
                    let refreshed = input.wait(notes, |cancel| connection.refreshed(cancel))?;
                    if input.stopped {
                        return Ok(Vec::new());
                    }
                    match refreshed {
                        Ok(next) => {
                            let next = Arc::new(next);
                            self.status.insert(name.clone(), summary(&next));
                            self.live.insert(name.clone(), next.clone());
                            found.push((name, Ok(next)));
                        }
                        Err(error) => {
                            self.live.remove(name);
                            self.report(name, error, only, notes)?;
                        }
                    }
                }
                None => {
                    found.push((name, Err(plans.len())));
                    names.push(name);
                    plans.push(plan);
                }
            }
        }
        let mut connected = Vec::new();
        if !plans.is_empty() {
            connected = input.wait(notes, move |cancel| crate::mcp::connect(plans, cancel))?;
            if input.stopped {
                return Ok(Vec::new());
            }
        }
        let mut connected: Vec<_> = connected.into_iter().map(Some).collect();
        let mut connections = Vec::new();
        for (name, place) in found {
            let connection = match place {
                Ok(connection) => connection,
                Err(index) => match connected[index].take() {
                    Some(Ok(connection)) => {
                        let message = summary(&connection);
                        let connection = Arc::new(connection);
                        if only.is_none() {
                            writeln!(notes, "[MCP {name} · {message}]")?;
                            self.live.insert(name.clone(), connection.clone());
                        }
                        self.status.insert(name.clone(), message);
                        connection
                    }
                    Some(Err(err)) => {
                        self.report(name, err, only, notes)?;
                        continue;
                    }
                    None => continue,
                },
            };
            connections.push(connection);
        }
        Ok(connections)
    }

    /// End each connection that the next turn does not use as it is: one that is off, gone from
    /// the settings, changed or no longer open. A look at one server (`only`) ends none.
    fn keep(&mut self, only: Option<&str>, wanted: &[(&String, Authorized)]) {
        if only.is_some() {
            return;
        }
        let used = |name: &String, connection: &Connection| {
            connection.is_open() && wanted.iter().any(|(wanted, plan)| *wanted == name && connection.serves(plan))
        };
        let ended: Vec<_> =
            self.live.extract_if(.., |name, connection| !used(name, connection)).map(|(_, c)| c).collect();
        crate::mcp::close(&ended);
    }

    /// End every connection. The next turn connects anew.
    pub(super) fn close(&mut self) {
        let ended: Vec<_> = std::mem::take(&mut self.live).into_values().collect();
        crate::mcp::close(&ended);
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
    use crate::cli::{Keyboard, McpCommand as Operation, Turn};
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
            let ended = turn.run(&mut Default::default(), keyboard.as_ref(), &mut Vec::new(), &mut notes).unwrap();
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
    fn a_server_goes_on_from_turn_to_turn_until_its_settings_change_or_the_session_ends() {
        let dir = crate::test_temp::case();
        let home = dir.path();
        fs::create_dir(home.join("mcp")).unwrap();
        let settings_file = home.join("mcp/mcp.toml");
        fs::write(&settings_file, settings("modern")).unwrap();
        let options = Options { home: Some(home.into()), cwd: Some(home.into()), ..Options::default() };
        let started = || fs::read_to_string(home.join("trace")).unwrap_or_default().matches("server/discover").count();
        // The fixture writes this file as it ends.
        let ended = || fs::remove_file(home.join("closed")).is_ok();
        let turn = |session: &mut Session| {
            let mut notes = Vec::new();
            let found = session.discover(&options, None, &mut Steering::new(None), &mut notes).unwrap();
            (found.len(), String::from_utf8(notes).unwrap())
        };
        let switch = |session: &mut Session, on: bool| {
            let op = Operation::Enable("demo".into(), on);
            session.command(op, &options, &mut Steering::new(None), &mut Vec::new()).unwrap();
        };
        let mut session = Session::default();
        assert!(turn(&mut session).1.contains("MCP demo · 2 tools"));
        // The next turn has the same program, and says nothing of it again.
        assert_eq!(turn(&mut session), (1, String::new()));
        assert_eq!((started(), ended()), (1, false));
        // Other settings: the program that ran with the old ones is ended, and one is started.
        fs::write(&settings_file, settings("modern").replace("call_timeout = 3", "call_timeout = 4")).unwrap();
        assert_eq!(turn(&mut session).0, 1);
        assert_eq!((started(), ended()), (2, true));
        // Off for the session: ended at once, and not started by a turn.
        switch(&mut session, false);
        assert!(ended());
        assert_eq!((turn(&mut session).0, started()), (0, 2));
        switch(&mut session, true);
        assert_eq!((turn(&mut session).0, started(), ended()), (1, 3, false));
        // A look at one server leaves the others as they are, and uses one that is connected.
        let mut nobody = Steering::new(None);
        assert!(session.discover(&options, Some("demo"), &mut nobody, &mut Vec::new()).is_ok());
        assert_eq!((started(), ended()), (3, false));
        drop(session);
        assert!(ended());
    }

    #[test]
    fn forcing_search_does_not_grant_the_call_or_enable_a_disabled_tool() {
        use crate::turn::engine::tests::{answer, scripted, tool};
        use serde_json::json;
        let command = crate::cli::parse(["--tool-search", "always"].map(String::from)).unwrap();
        assert!(crate::cli::parse(["--tool-search", "bogus"].map(String::from)).is_err());
        let (engine, transport, request) = scripted(vec![
            tool("search_tools", json!({"query":"echo"})),
            tool("demo__echo", json!({"text":"test"})),
            answer(json!({"content":"done"}), "stop"),
        ]);
        let home = request.workspace.as_ref().unwrap().clone();
        fs::create_dir(home.join("mcp")).unwrap();
        fs::write(home.join("mcp/mcp.toml"), settings("modern") + "disabled_tools = ['echo.2']\n").unwrap();
        let options = Options { home: Some(home.clone()), cwd: Some(home.clone()), ..command.options };
        let mut notes = Vec::new();
        let turn = Turn { engine: &engine, options: &options, request, skill: None };
        let end = turn.run(&mut Default::default(), None, &mut Vec::new(), &mut notes).unwrap();
        assert!(!end.failed);
        let sent = transport.requests.lock().unwrap();
        assert!(!sent[0]["tools"].to_string().contains("demo__echo"));
        let visible = sent[1]["tools"].to_string();
        assert!(visible.contains("demo__echo") && !visible.contains("demo__echo_2"));
        assert!(String::from_utf8_lossy(&notes).contains("refused"));
        assert!(!fs::read_to_string(home.join("trace")).unwrap().contains("tools/call"));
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
        let ended = turn.run(&mut Default::default(), Some(&keyboard), &mut Vec::new(), &mut notes).unwrap();
        assert!(ended.failed && ended.session.is_none());
        assert!(String::from_utf8_lossy(&notes).contains("Stopped"));
        assert_eq!(keyboard.prompt().unwrap().as_deref(), Some("next"));
    }
}
