//! A host explicitly chooses the configuration files. Credentials stay unresolved until connection time.
//!
//! Each server is read by itself: one that cannot be used is set aside with the reason, and the
//! others stay. A home file is the host's own and is read strictly, so that a misspelled filter
//! is not taken for no filter. A project file is written for other programs as well, and what
//! is not known in it is passed over.

use serde::Deserialize;
use serde::de::IgnoredAny;
use std::collections::BTreeMap;
use std::path::Path;
use url::Url;

use super::Error;

#[derive(Default)]
pub struct Config {
    servers: BTreeMap<String, Server>,
    rejected: BTreeMap<String, String>,
}

/// The home file, before its servers are looked at one by one.
#[derive(Deserialize)]
struct Home {
    #[serde(default)]
    servers: BTreeMap<String, serde_json::Value>,
    #[serde(flatten)]
    unknown: BTreeMap<String, IgnoredAny>,
}

/// A project's file, the same. Each file has its one name for the servers.
#[derive(Deserialize)]
struct Project {
    #[serde(default, rename = "mcpServers")]
    servers: BTreeMap<String, serde_json::Value>,
}

/// Settings for a single tool provider. Deliberately lacks Debug to avoid printing credentials.
#[derive(Clone, PartialEq, Deserialize)]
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
    /// The groups of protocol methods that the model gets as tools of this server.
    #[serde(default)]
    operations: Vec<String>,
    #[serde(skip)]
    project: bool,
    /// Settings that are not known here.
    #[serde(flatten)]
    unknown: BTreeMap<String, IgnoredAny>,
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

    /// Whether the methods of this group are offered to the model as tools, where the server
    /// has them: resources, prompts, skills or tasks. None is, unless the settings name it:
    /// each is one more tool in every request of the model, whether it is used or not.
    pub fn offers(&self, group: &str) -> bool {
        self.operations.iter().any(|named| named == group)
    }

    /// What is wrong with these settings, if anything. Names a setting and never a value.
    fn check(&self) -> Result<(), String> {
        let fail = |why: &str| Err(why.to_owned());
        if self.operations.iter().any(|named| !["resources", "prompts", "skills", "tasks"].contains(&named.as_str())) {
            return fail("operations are resources, prompts, skills and tasks");
        }
        if !(1..=600).contains(&self.connect_timeout) {
            return fail("connect_timeout is 1 to 600 seconds");
        }
        if !(1..=3600).contains(&self.call_timeout) {
            return fail("call_timeout is 1 to 3600 seconds");
        }
        if self.kind.as_deref().is_some_and(|kind| kind != self.transport()) {
            return fail("type is stdio with command, or http with url");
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
        let file: Home = toml::from_str(text).map_err(|error| {
            let line = error.span().map(|at| text[..at.start].lines().count().max(1));
            let place = line.map(|n| format!("line {n}: ")).unwrap_or_default();
            Error::Format { what: "mcp.toml", reason: format!("{place}{}", super::unquoted(error.message())) }
        })?;
        if let Some(key) = file.unknown.keys().next() {
            let reason = format!("unknown setting `{}`", crate::util::cut(key, 64));
            return Err(Error::Format { what: "mcp.toml", reason });
        }
        let mut config = Self::default();
        config.admit(file.servers, false);
        Ok(config)
    }

    /// An absent home configuration enables no servers.
    pub fn load(path: &Path) -> Result<Self, Error> {
        match read(path)? {
            None => Ok(Self::default()),
            Some(text) => Self::parse(&text),
        }
    }

    /// Read .mcp.json only on explicit opt-in. The home file always wins, even for an entry
    /// that is disabled or cannot be used.
    pub fn include_project(&mut self, folder: &Path) -> Result<(), Error> {
        if let Some(text) = read(&folder.join(".mcp.json"))? {
            let file: Project = serde_json::from_str(&text)
                .map_err(|error| Error::Format { what: ".mcp.json", reason: super::unquoted(&error.to_string()) })?;
            self.admit(file.servers, true);
        }
        Ok(())
    }

    fn admit(&mut self, entries: BTreeMap<String, serde_json::Value>, project: bool) {
        for (name, settings) in entries {
            if self.servers.contains_key(&name) || self.rejected.contains_key(&name) {
                continue;
            }
            match Server::read(&name, settings, project) {
                Ok(server) => drop(self.servers.insert(name, server)),
                Err(reason) => {
                    // The name is as unchecked as the rest: it is shown, so it is made safe to show.
                    let mut shown = crate::util::cut(&name, 64);
                    shown.retain(|c| !c.is_control());
                    self.rejected.insert(shown, reason);
                }
            }
        }
    }

    /// The servers that can be used.
    pub fn servers(&self) -> &BTreeMap<String, Server> {
        &self.servers
    }

    /// The entries that cannot, each with what is wrong with it.
    pub fn rejected(&self) -> &BTreeMap<String, String> {
        &self.rejected
    }
}

impl Server {
    fn read(name: &str, settings: serde_json::Value, project: bool) -> Result<Self, String> {
        if name.is_empty() || name.len() > 64 || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err("a name is 1 to 64 letters, digits, dots, - and _".into());
        }
        let mut server: Self = serde_json::from_value(settings).map_err(|error| super::unquoted(&error.to_string()))?;
        if !project && let Some(key) = server.unknown.keys().next() {
            return Err(format!("unknown setting `{}`", crate::util::cut(key, 64)));
        }
        server.check()?;
        server.project = project;
        Ok(server)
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
    fn one_unusable_entry_leaves_the_others_and_a_project_file_may_hold_more_than_is_known() {
        let dir = crate::test_temp::case();
        // As another client writes it: a key for itself, a transport that is not spoken here.
        std::fs::write(
            dir.path().join(".mcp.json"),
            r#"{"inputs":[],"mcpServers":{
                "docs":{"type":"http","url":"https://example.org/mcp","autoApprove":["search"]},
                "old":{"type":"sse","url":"https://example.org/sse"},
                "named":{"type":"streamable-http","url":"https://example.org/mcp"},
                "local":{"command":"other"}}}"#,
        )
        .unwrap();
        let mut config =
            Config::parse("[servers.local]\ncommand='demo'\n[servers.typo]\ncommand='x'\nallowed_tool=[]").unwrap();
        config.include_project(dir.path()).unwrap();
        assert_eq!(config.servers().keys().collect::<Vec<_>>(), ["docs", "local"]);
        assert!(!config.servers()["local"].from_project());
        assert_eq!(config.rejected()["typo"], "unknown setting `allowed_tool`");
        assert!(config.rejected()["old"].starts_with("type is stdio with command"));
        // The transport at an address has one name here.
        assert_eq!(config.rejected()["named"], config.rejected()["old"]);
        // The shape of the whole file is still checked where the file is the host's own.
        assert!(Config::parse("[server.local]\ncommand='demo'").is_err());
        // Each file has its own name for the servers, and the name of the other is not one of its settings.
        assert!(Config::parse("[mcpServers.local]\ncommand='demo'").is_err());
        std::fs::write(dir.path().join(".mcp.json"), r#"{"servers":{"other":{"command":"demo"}}}"#).unwrap();
        let mut config = Config::default();
        config.include_project(dir.path()).unwrap();
        assert!(config.servers().is_empty() && config.rejected().is_empty());
    }

    #[test]
    fn validates_transport_and_filters_before_connecting() {
        for text in [
            "url='file:///data'",
            "url='https://user:key@example.com'",
            "command='x'\nurl='https://localhost'",
            "command='x'\nconnect_timeout=0",
            "command='x'\noperations=['all']",
            "command='x'\nallowed_tool=[]",
        ] {
            let config = Config::parse(&format!("[servers.x]\n{text}")).unwrap();
            assert!(config.servers().is_empty() && config.rejected().contains_key("x"), "{text}");
        }
        // What is wrong is said, and what the file holds is not repeated.
        let wrong = |text: &str| Config::parse(text).unwrap().rejected()["x"].clone();
        assert_eq!(wrong("[servers.x]\nurl='ftp://a'"), "url is https, or http on this computer");
        let typed = wrong("[servers.x]\ncommand='x'\nenv={KEY='v'}\nheaders='Bearer written-secret'");
        assert!(typed.contains("expected a map") && !typed.contains("written-secret"), "{typed}");
        let broken = Config::parse("[servers.x]\ncommand='x'\nargs=[\n").err().unwrap().to_string();
        assert!(broken.starts_with("invalid mcp.toml: line "), "{broken}");
        let c = Config::parse("[servers.test]\ncommand='x'\nallowed_tools=['a','b']\ndisabled_tools=['b']").unwrap();
        let s = &c.servers()["test"];
        assert!(s.permits("a") && !s.permits("b") && !s.permits("c"));
    }
}
