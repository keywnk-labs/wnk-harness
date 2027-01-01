//! A host explicitly chooses the configuration files. Credentials stay unresolved until connection time.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;
use url::Url;

use super::Error;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    #[serde(alias = "mcpServers")]
    servers: BTreeMap<String, Server>,
}

/// Settings for a single tool provider. Deliberately lacks Debug to avoid printing credentials.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    #[serde(default = "on")]
    enabled: bool,
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    pub(super) command: Option<String>,
    #[serde(default)]
    pub(super) args: Vec<String>,
    #[serde(default)]
    pub(super) env: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) url: Option<String>,
    #[serde(default)]
    pub(super) headers: BTreeMap<String, String>,
    #[serde(default = "connect_seconds")]
    pub(super) connect_timeout: u64,
    #[serde(default = "call_seconds")]
    pub(super) call_timeout: u64,
    #[serde(default)]
    allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    disabled_tools: Vec<String>,
    #[serde(skip)]
    project: bool,
}

fn on() -> bool {
    true
}
fn connect_seconds() -> u64 {
    20
}
fn call_seconds() -> u64 {
    300
}

impl Server {
    pub fn enabled(&self) -> bool {
        self.enabled
    }
    pub fn from_project(&self) -> bool {
        self.project
    }
    pub fn transport(&self) -> &'static str {
        if self.command.is_some() { "stdio" } else { "http" }
    }

    /// Match original server names before adapting them for a model. A denial always wins.
    pub fn permits(&self, tool: &str) -> bool {
        self.allowed_tools.as_ref().is_none_or(|list| list.iter().any(|s| s == tool))
            && !self.disabled_tools.iter().any(|s| s == tool)
    }

    /// What is wrong with these settings, if anything. Names a setting and never a value.
    fn check(&self) -> Result<(), String> {
        let fail = |why: &str| Err(why.to_owned());
        if !(1..=600).contains(&self.connect_timeout) {
            return fail("connect_timeout is 1 to 600 seconds");
        }
        if !(1..=3600).contains(&self.call_timeout) {
            return fail("call_timeout is 1 to 3600 seconds");
        }
        if let Some(kind) = self.kind.as_deref()
            && kind != self.transport()
            && !(kind == "streamable-http" && self.url.is_some())
        {
            return fail("type is stdio with command, or http or streamable-http with url");
        }
        match (&self.command, &self.url) {
            (Some(command), None) => {
                if command.trim().is_empty() || command.contains(char::is_control) {
                    return fail("command is empty or holds a control character");
                }
                if self.args.iter().any(|s| s.contains(char::is_control)) {
                    return fail("args hold a control character");
                }
                if !self.headers.is_empty() {
                    return fail("headers need url, and command takes env");
                }
                match self.env.keys().find(|k| !valid_variable(k)) {
                    Some(key) => Err(format!("env name {key} is not letters, digits and _")),
                    None => Ok(()),
                }
            }
            (None, Some(url)) => {
                if !self.args.is_empty() || !self.env.is_empty() {
                    return fail("args and env need command, and url takes headers");
                }
                let Ok(url) = Url::parse(url) else { return fail("url is not a URL") };
                if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
                    return fail("url holds a user, a password or a fragment");
                }
                let local = match url.host() {
                    Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                    Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                    Some(url::Host::Domain(name)) => name == "localhost",
                    None => false,
                };
                if url.scheme() == "https" || (url.scheme() == "http" && local) {
                    Ok(())
                } else {
                    fail("url is https, or http on this computer")
                }
            }
            (Some(_), Some(_)) => fail("set command or url, not both"),
            (None, None) => fail("set command or url"),
        }
    }
}

pub(super) fn valid_variable(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

impl Config {
    /// Parse home settings without accessing the environment or starting programs.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let config: Self = toml::from_str(text).map_err(|error| {
            let line = error.span().map(|at| text[..at.start].lines().count().max(1));
            let place = line.map(|n| format!("line {n}: ")).unwrap_or_default();
            Error::Format { what: "mcp.toml", reason: format!("{place}{}", super::unquoted(error.message())) }
        })?;
        config.verify()?;
        Ok(config)
    }

    /// An absent home configuration enables no servers.
    pub fn load(path: &Path) -> Result<Self, Error> {
        match read(path)? {
            None => Ok(Self::default()),
            Some(text) => Self::parse(&text),
        }
    }

    /// Read .mcp.json only on explicit opt-in. The home file always wins, even for disabled entries.
    pub fn include_project(&mut self, folder: &Path) -> Result<(), Error> {
        if let Some(text) = read(&folder.join(".mcp.json"))? {
            let project: Self = serde_json::from_str(&text)
                .map_err(|error| Error::Format { what: ".mcp.json", reason: super::unquoted(&error.to_string()) })?;
            project.verify()?;
            for (name, mut server) in project.servers {
                server.project = true;
                self.servers.entry(name).or_insert(server);
            }
        }
        Ok(())
    }

    pub fn servers(&self) -> &BTreeMap<String, Server> {
        &self.servers
    }

    fn verify(&self) -> Result<(), Error> {
        if self.servers.len() > 64 {
            return Err(Error::Limit);
        }
        for (name, server) in &self.servers {
            if name.is_empty()
                || name.len() > 64
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                let reason = "a name is 1 to 64 letters, digits, dots, - and _".to_owned();
                return Err(Error::Invalid { server: crate::util::cut(name, 64), reason });
            }
            server.check().map_err(|reason| Error::Invalid { server: name.clone(), reason })?;
        }
        Ok(())
    }
}

fn read(path: &Path) -> Result<Option<String>, Error> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::Read(error)),
    };
    let mut text = String::new();
    file.take(1024 * 1024 + 1).read_to_string(&mut text).map_err(Error::Read)?;
    if text.len() > 1024 * 1024 {
        return Err(Error::Limit);
    }
    Ok(Some(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_is_opt_in_and_cannot_override_home() {
        let dir = crate::test_temp::case();
        std::fs::write(
            dir.path().join(".mcp.json"),
            r#"{"mcpServers":{"local":{"command":"other"},"docs":{"type":"http","url":"https://example.org/mcp"}}}"#,
        )
        .unwrap();
        let mut config = Config::parse("[servers.local]\ncommand='demo'\nenabled=false").unwrap();
        assert_eq!(config.servers().len(), 1);
        config.include_project(dir.path()).unwrap();
        assert!(!config.servers()["local"].enabled());
        assert!(config.servers()["docs"].from_project());
    }

    #[test]
    fn validates_transport_and_filters_before_connecting() {
        for text in [
            "url='file:///data'",
            "url='https://user:key@example.com'",
            "command='x'\nurl='https://localhost'",
            "command='x'\nconnect_timeout=0",
            "command='x'\nallowed_tool=[]",
        ] {
            assert!(Config::parse(&format!("[servers.x]\n{text}")).is_err());
        }
        // What is wrong is said, and what the file holds is not repeated.
        let wrong = |text: &str| Config::parse(text).err().unwrap().to_string();
        assert_eq!(wrong("[servers.x]\nurl='ftp://a'"), "invalid MCP server x: url is https, or http on this computer");
        let typed = wrong("[servers.x]\ncommand='x'\nenv={KEY='v'}\nheaders='Bearer written-secret'");
        assert!(typed.starts_with("invalid mcp.toml: line 4: ") && !typed.contains("written-secret"), "{typed}");
        assert!(wrong("[servers.x]\ncommand='x'\nallowed_tool=[]").contains("`allowed_tool`"));
        let c = Config::parse("[servers.test]\ncommand='x'\nallowed_tools=['a','b']\ndisabled_tools=['b']").unwrap();
        let s = &c.servers()["test"];
        assert!(s.permits("a") && !s.permits("b") && !s.permits("c"));
    }
}
