//! All commands here work without a model. Login, Test and Tools contact a server.

use super::{Options, Session, Steering, load};
use anyhow::{bail, ensure};
use std::io::Write;

const TEMPLATE: &str = r#"# Enable only servers you have reviewed. Use environment variables for credentials.
# Run wnk-harness --mcp-list, then wnk-harness --mcp-test docs.
#
# [servers.docs]
# enabled = false
# url = "https://example.com/mcp"
# headers = { Authorization = "Bearer ${DOCS_TOKEN}" }
# connect_timeout = 20
# call_timeout = 300
# allowed_tools = ["search"]
# disabled_tools = ["delete"]
# operations = ["resources", "prompts"]
#
# [servers.local]
# enabled = false
# command = "my-mcp-server"
# args = ["stdio"]
# env = { API_KEY = "${MY_SERVICE_KEY}" }
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    Init,
    List,
    Reload,
    Login(String, Option<String>),
    Logout(String),
    Test(String),
    Tools(Option<String>),
    Enable(String, bool),
}

impl Operation {
    /// Whether it reaches a server. The others only read the settings.
    pub fn connects(&self) -> bool {
        matches!(self, Self::Test(_) | Self::Tools(_) | Self::Login(..))
    }

    pub(in crate::cli) fn interactive(args: &str) -> anyhow::Result<Self> {
        let args: Vec<_> = args.split_whitespace().collect();
        Ok(match args.as_slice() {
            [] | ["list"] => Self::List,
            ["reload"] => Self::Reload,
            ["login", name] => Self::Login((*name).into(), None),
            ["login", name, id] => Self::Login((*name).into(), Some((*id).into())),
            ["logout", name] => Self::Logout((*name).into()),
            ["test", name] => Self::Test((*name).to_owned()),
            ["tools"] => Self::Tools(None),
            ["tools", name] => Self::Tools(Some((*name).to_owned())),
            [action @ ("enable" | "disable"), name] => Self::Enable((*name).to_owned(), *action == "enable"),
            _ => bail!(
                "/mcp [list | reload | login <name> [client-id] | logout <name> | tools [name] | test <name> | enable <name> | disable <name>]"
            ),
        })
    }
}

impl Session {
    pub(in crate::cli) fn command(
        &mut self,
        op: Operation,
        options: &Options,
        input: &mut Steering<'_>,
        notes: &mut dyn Write,
    ) -> anyhow::Result<String> {
        if op == Operation::Init {
            let dir = options.mcp_dir();
            std::fs::create_dir_all(&dir)?;
            let path = dir.join("mcp.toml");
            match std::fs::File::create_new(&path) {
                Ok(mut file) => file.write_all(TEMPLATE.as_bytes())?,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && path.is_file() => {}
                Err(error) => return Err(error.into()),
            }
            return Ok(path.display().to_string());
        }
        if let Operation::Logout(name) = &op {
            self.credentials.remove(name);
            self.status.remove(name);
            if let Some(connection) = self.live.remove(name) {
                connection.close();
            }
            return Ok(trf!("Cleared local OAuth credentials for {name}", "已清除 {name} 的本機 OAuth 憑證"));
        }
        if let Operation::Login(name, id) = &op {
            use crate::mcp::{Trust, oauth};
            let config = load(options)?;
            let folder = options.workspace().ok_or_else(|| anyhow::anyhow!("No workspace for MCP"))?;
            let pending = config.resolve(name, &folder, &|key| std::env::var(key).ok())?;
            if pending.launch().project {
                let mut trust = Trust::at(options.mcp_dir().join("mcp-trust.json"));
                ensure!(super::approve(&pending.launch(), &mut trust, input, notes)?, "MCP launch was not approved");
            }
            let plan = pending.allow();
            let login = input.wait(notes, |cancel| oauth::Login::start(&plan, id.as_deref(), cancel))??;
            writeln!(
                notes,
                "{}\n{}",
                tr!("Open this link to sign in. Use /stop to cancel.", "請開啟連結登入，輸入 /stop 可取消。"),
                login.url()
            )?;
            notes.flush()?;
            let credentials = input.wait(notes, move |cancel| login.finish(cancel))??;
            self.credentials.insert(name.clone(), credentials);
            self.status.remove(name);
            if let Some(connection) = self.live.remove(name) {
                connection.close();
            }
            return Ok(trf!("Signed in to {name} for this session", "本次工作階段已登入 {name}"));
        }
        if op.connects() {
            let name = match &op {
                Operation::Test(name) | Operation::Tools(Some(name)) => Some(name.as_str()),
                _ => None,
            };
            let connections = match name {
                Some(name) => vec![self.look(options, name, input, notes)?],
                None => self.discover(options, input, notes)?,
            };
            ensure!(!input.stopped, "MCP discovery stopped");
            ensure!(!connections.is_empty(), "No available MCP servers");
            let mut lines = Vec::new();
            for connection in connections {
                lines.push(format!("{} · {}", connection.name(), super::summary(&connection)));
                if matches!(op, Operation::Tools(_)) {
                    for tool in connection.tools() {
                        lines.push(format!("  {}  {}", tool.name, tool.description.replace(['\n', '\t'], " ")));
                    }
                }
            }
            return Ok(lines.join("\n"));
        }
        let config = load(options)?;
        match op {
            Operation::Reload => {
                self.status.clear();
                self.close();
            }
            Operation::Enable(name, enabled) => {
                ensure!(config.servers().contains_key(&name), "Unknown MCP server");
                self.status.remove(&name);
                if let Some(connection) = self.live.remove(&name).filter(|_| !enabled) {
                    connection.close();
                }
                self.overrides.insert(name, enabled);
            }
            _ => {}
        }
        let mut lines = Vec::new();
        for (name, server) in config.servers() {
            let state =
                if self.enabled(name, server) { tr!("enabled", "已啟用") } else { tr!("disabled", "已停用") };
            let source = super::source_label(server.from_project());
            let mut line = format!("{name} · {} · {state} · {source}", server.transport());
            if let Some(last) = self.status.get(name) {
                line.push_str(&trf!(" · last: {last}", " · 上次：{last}"));
            }
            lines.push(line);
        }
        for (name, reason) in config.rejected() {
            lines.push(trf!("{name} · not usable: {reason}", "{name} · 無法使用：{reason}"));
        }
        if lines.is_empty() {
            lines.push(
                tr!(
                    "No MCP servers. Run --mcp-init to create mcp/mcp.toml.",
                    "沒有 MCP 伺服器。使用 --mcp-init 建立 mcp/mcp.toml。"
                )
                .into(),
            );
        }
        Ok(lines.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{parse, run};
    use crate::mcp::tests::settings;
    use std::fs;

    #[test]
    fn oauth_commands_require_an_explicit_target_and_login_is_a_connection() {
        let login = Operation::interactive("login docs client").unwrap();
        assert!(login.connects());
        assert_eq!(login, Operation::Login("docs".into(), Some("client".into())));
        assert_eq!(Operation::interactive("login docs").unwrap(), Operation::Login("docs".into(), None));
        assert!(!Operation::interactive("logout docs").unwrap().connects());
        assert!(Operation::interactive("login").is_err());
    }

    #[test]
    fn init_and_diagnostics_do_not_need_models_or_call_tools() {
        let dir = crate::test_temp::case();
        let path = dir.path();
        let home = path.to_str().unwrap();
        let run_cmd = |flags: &[&str]| {
            let command =
                parse(["--home", home, "-C", home].into_iter().chain(flags.iter().copied()).map(String::from)).unwrap();
            let (mut out, mut notes) = (Vec::new(), Vec::new());
            let code = run(command, &mut &b""[..], &mut out, &mut notes).unwrap();
            (code, String::from_utf8(out).unwrap(), String::from_utf8(notes).unwrap())
        };
        let (code, out, _) = run_cmd(&["--mcp-init"]);
        assert_eq!(code, 0);
        let config = path.join("mcp").join("mcp.toml");
        assert_eq!(out.trim(), config.to_str().unwrap());
        assert!(!path.join("mcp.toml").exists());
        assert!(run_cmd(&["--mcp-list"]).1.contains("No MCP servers"));
        fs::write(&config, settings("modern")).unwrap();
        assert_eq!(run_cmd(&["--mcp-init"]).0, 0);
        assert_eq!(fs::read_to_string(config).unwrap(), settings("modern"));
        let list = run_cmd(&["--mcp-list"]).1;
        assert!(list.contains("demo") && list.contains("mcp/mcp.toml"));
        // A server of the home settings is the user's own: it runs with nobody to ask.
        assert!(!path.join("trace").exists());
        for args in [&["--mcp-test", "demo"][..], &["--mcp-tools", "demo"], &["--mcp-tools"]] {
            let (code, out, notes) = run_cmd(args);
            assert_eq!(code, 0, "{notes}");
            assert!(out.contains("2 tools"));
            assert_eq!(out.contains("echo.2"), args[0] == "--mcp-tools");
        }
        assert!(!fs::read_to_string(path.join("trace")).unwrap().contains("tools/call"));
        assert!(!path.join("threads").exists());
        assert!(parse(["--usage", "--mcp-init"].map(String::from)).is_err());
        assert!(parse(["--mcp-test"].map(String::from)).is_err());
        assert!(parse(["--mcp-tools", "a", "b"].map(String::from)).is_err());
    }

    #[test]
    fn interactive_switches_are_session_only_and_project_servers_are_opt_in() {
        let dir = crate::test_temp::case();
        let path = dir.path();
        fs::write(path.join(".mcp.json"), r#"{"mcpServers":{"example":{"command":"demo"}}}"#).unwrap();
        let mut opts = Options { home: Some(path.into()), cwd: Some(path.into()), ..Options::default() };
        assert!(load(&opts).unwrap().servers().is_empty());
        opts.trust_project_mcp = true;
        let mut session = Session::default();
        let mut run = |line| {
            session
                .command(Operation::interactive(line).unwrap(), &opts, &mut Steering::new(None), &mut Vec::new())
                .unwrap()
        };
        assert!(run("").contains("example"));
        assert!(run("disable example").contains("disabled"));
        assert!(run("reload").contains("disabled"));
        assert!(run("enable example").contains("enabled"));
        assert!(run("list").contains(".mcp.json"));
        assert!(!path.join("mcp").exists());
        assert!(!path.join("mcp.toml").exists());
        assert!(Operation::interactive("test").is_err());
    }
}
