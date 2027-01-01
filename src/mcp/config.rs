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

    fn valid(&self) -> bool {
        if !(1..=600).contains(&self.connect_timeout)
            || !(1..=3600).contains(&self.call_timeout)
            || self
                .kind
                .as_deref()
                .is_some_and(|k| k != self.transport() && !(k == "streamable-http" && self.url.is_some()))
        {
            return false;
        }
        match (&self.command, &self.url) {
            (Some(command), None) => {
                !command.trim().is_empty()
                    && self.headers.is_empty()
                    && self.env.keys().all(|k| valid_variable(k))
                    && !command.contains(char::is_control)
                    && !self.args.iter().any(|s| s.contains(char::is_control))
            }
            (None, Some(url)) => {
                self.args.is_empty()
                    && self.env.is_empty()
                    && Url::parse(url).is_ok_and(|url| {
                        url.username().is_empty()
                            && url.password().is_none()
                            && url.fragment().is_none()
                            && (url.scheme() == "https"
                                || (url.scheme() == "http"
                                    && match url.host() {
                                        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                                        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                                        Some(url::Host::Domain(name)) => name == "localhost",
                                        None => false,
                                    }))
                    })
            }
            _ => false,
        }
    }
}

pub(super) fn valid_variable(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
}

impl Config {
    /// Parse home settings without accessing the environment or starting programs.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let config: Self = toml::from_str(text).map_err(|_| Error::Format("mcp.toml"))?;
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
            let project: Self = serde_json::from_str(&text).map_err(|_| Error::Format(".mcp.json"))?;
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
                return Err(Error::Format("server name"));
            }
            if !server.valid() {
                return Err(Error::Invalid(name.clone()));
            }
        }
        Ok(())
    }
}

fn read(path: &Path) -> Result<Option<String>, Error> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Error::Read),
    };
    let mut text = String::new();
    file.take(1024 * 1024 + 1).read_to_string(&mut text).map_err(|_| Error::Read)?;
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
        let c = Config::parse("[servers.test]\ncommand='x'\nallowed_tools=['a','b']\ndisabled_tools=['b']").unwrap();
        let s = &c.servers()["test"];
        assert!(s.permits("a") && !s.permits("b") && !s.permits("c"));
    }
}
