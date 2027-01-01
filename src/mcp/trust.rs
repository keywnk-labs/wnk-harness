//! Resolve variables only for selected servers. Approval binds the actual program, arguments, folder and environment.

use super::{Config, Error, Server};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Details a host can show without revealing credentials.
pub struct Launch<'a> {
    pub name: &'a str,
    pub project: bool,
    pub program: &'a Path,
    pub args: &'a [String],
    pub folder: &'a Path,
    pub variables: Vec<&'a str>,
    fingerprint: String,
}

/// Persistent approvals contain only digests. The host selects the trusted store, outside the project.
pub struct Trust(PathBuf);

impl Trust {
    pub fn at(path: PathBuf) -> Self {
        Self(path)
    }
    fn entries(&self) -> BTreeSet<String> {
        std::fs::read(&self.0).ok().and_then(|data| serde_json::from_slice(&data).ok()).unwrap_or_default()
    }
    pub fn allows(&self, launch: &Launch<'_>) -> bool {
        self.entries().contains(&launch.fingerprint)
    }
    pub fn remember(&self, launch: &Launch<'_>) -> Result<(), Error> {
        let mut entries = self.entries();
        entries.insert(launch.fingerprint.clone());
        if let Some(dir) = self.0.parent() {
            std::fs::create_dir_all(dir).map_err(Error::Trust)?;
        }
        let data = serde_json::to_vec(&entries).map_err(|error| Error::Trust(error.into()))?;
        std::fs::write(&self.0, data).map_err(Error::Trust)
    }
}

pub(super) type Variables = BTreeMap<String, String>;

/// The values of the environment variables that the settings refer to, longest first. Only
/// these are credentials: a value written in the settings is one the user chose to show there.
/// Never derive Debug.
#[derive(Default)]
pub(super) struct Secrets(Vec<String>);

/// A shorter value is no credential, and text that happens to hold it would lose its meaning.
const SECRET_MIN: usize = 8;

impl Secrets {
    fn expand(&mut self, values: &Variables, get: &dyn Fn(&str) -> Option<String>) -> Result<Variables, Error> {
        let mut resolved = Variables::new();
        for (key, value) in values {
            let mut rest = value.as_str();
            let mut text = String::new();
            while let Some((before, after)) = rest.split_once("${") {
                let unfinished = || Error::Environment(format!("{key} holds a ${{…}} that names no variable"));
                let (name, tail) = after.split_once('}').ok_or_else(unfinished)?;
                if !super::config::valid_variable(name) {
                    return Err(unfinished());
                }
                let unset = || Error::Environment(format!("environment variable {name} is not set"));
                let secret = get(name).filter(|v| !v.is_empty()).ok_or_else(unset)?;
                text.push_str(before);
                text.push_str(&secret);
                if secret.len() >= SECRET_MIN {
                    self.0.push(secret);
                }
                rest = tail;
            }
            text.push_str(rest);
            resolved.insert(key.clone(), text);
        }
        // A structured tool result can reflect a credential as a JSON string.
        let escaped: Vec<_> = self
            .0
            .iter()
            .filter_map(|s| {
                let quoted = serde_json::to_string(s).ok()?;
                let text = &quoted[1..quoted.len() - 1];
                (text != s).then(|| text.to_owned())
            })
            .collect();
        self.0.extend(escaped);
        self.0.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        self.0.dedup();
        Ok(resolved)
    }

    pub(super) fn clean(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for secret in &self.0 {
            if out.contains(secret) {
                out = out.replace(secret, "[redacted]");
            }
        }
        out.retain(|c| !c.is_control() || matches!(c, '\n' | '\t'));
        out
    }

    /// Clean each text in a schema. Its shape stays as the server gave it.
    pub(super) fn scrub(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(text) => *text = self.clean(text),
            serde_json::Value::Array(items) => items.iter_mut().for_each(|item| self.scrub(item)),
            serde_json::Value::Object(fields) => fields.values_mut().for_each(|field| self.scrub(field)),
            _ => {}
        }
    }
}

/// An approved connection plan. No program runs until the caller connects.
pub struct Authorized {
    pub(super) name: String,
    pub(super) server: Server,
    pub(super) local: Option<(PathBuf, PathBuf)>,
    pub(super) variables: Variables,
    pub(super) secrets: Secrets,
}

impl Config {
    /// Explicitly select a server. For automatic selection check [Server::enabled] first.
    /// `variable` says what an environment variable holds, as `std::env::var` does.
    pub fn authorize(
        &self,
        name: &str,
        folder: &Path,
        variable: &dyn Fn(&str) -> Option<String>,
        approve: impl FnOnce(&Launch<'_>) -> bool,
    ) -> Result<Authorized, Error> {
        let unusable = || self.rejected().get(name).map_or(Error::Unknown, |why| Error::Invalid(why.clone()));
        let (name, server) = self.servers().get_key_value(name).ok_or_else(unusable)?;
        let mut secrets = Secrets::default();
        let values = if server.command.is_some() { &server.env } else { &server.headers };
        let variables = secrets.expand(values, variable)?;
        let local = if let Some(command) = &server.command {
            let lost = |error: std::io::Error| Error::Program(format!("the working directory is not usable: {error}"));
            let folder = folder.canonicalize().map_err(lost)?;
            let missing = || Error::Program(format!("the program {command} was not found"));
            let program = which::which_in(command, std::env::var_os("PATH"), &folder).map_err(|_| missing())?;
            let program = std::path::absolute(program).map_err(|_| missing())?;
            let identity = (name, server.from_project(), command, &program, &server.args, &folder, values, &variables);
            let bytes = serde_json::to_vec(&identity).map_err(|_| missing())?;
            let launch = Launch {
                name,
                project: server.from_project(),
                program: &program,
                args: &server.args,
                folder: &folder,
                variables: values.keys().map(String::as_str).collect(),
                fingerprint: crate::util::base64(&Sha256::digest(bytes)),
            };
            if !approve(&launch) {
                return Err(Error::Denied);
            }
            Some((program, folder))
        } else {
            None
        };
        Ok(Authorized { name: name.clone(), server: server.clone(), local, variables, secrets })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_both_embedded_and_bare_credentials() {
        let mut secrets = Secrets::default();
        let vars = Variables::from([("Authorization".into(), "Bearer ${TOKEN}".into())]);
        let unset = secrets.expand(&vars, &|_| None).err().unwrap();
        assert_eq!(unset.to_string(), "environment variable TOKEN is not set");
        let output = secrets.expand(&vars, &|_| Some("secret-value".into())).unwrap();
        assert_eq!(output["Authorization"], "Bearer secret-value");
        assert_eq!(secrets.clean("Bearer secret-value and secret-value"), "Bearer [redacted] and [redacted]");
        let token = r#"quoted"token\example"#;
        secrets.expand(&vars, &|_| Some(token.to_owned())).unwrap();
        assert_eq!(secrets.clean(&serde_json::json!({"k":token}).to_string()), r#"{"k":"[redacted]"}"#);
    }

    #[test]
    fn a_setting_written_in_the_file_or_a_short_value_is_no_credential() {
        let mut secrets = Secrets::default();
        let vars = Variables::from([
            ("LOG_LEVEL".into(), "object".into()),
            ("RETRIES".into(), "${RETRIES}".into()),
            ("KEY".into(), "${KEY}".into()),
        ]);
        let get = |name: &str| Some(if name == "KEY" { "long-secret-key" } else { "2" }.to_owned());
        assert_eq!(secrets.expand(&vars, &get).unwrap()["RETRIES"], "2");
        let mut schema = serde_json::json!({"type":"object","maxItems":2,"default":"long-secret-key"});
        secrets.scrub(&mut schema);
        assert_eq!(schema, serde_json::json!({"type":"object","maxItems":2,"default":"[redacted]"}));
        assert_eq!(secrets.clean("echo.2 object"), "echo.2 object");
    }

    #[test]
    fn trust_is_scoped_and_does_not_record_credentials() {
        let dir = crate::test_temp::case();
        let file = dir.path().join("trust.json");
        let trust = Trust::at(file.clone());
        let cfg = |arg: &str| {
            Config::parse(&format!(
                "[servers.local]\ncommand='{}'\nargs=['{}']\nenv={{KEY='secret-value'}}",
                std::env::current_exe().unwrap().display(),
                arg
            ))
            .unwrap()
        };
        let first = cfg("a");
        let none = |_: &str| None;
        assert!(matches!(first.authorize("local", dir.path(), &none, |_| false), Err(Error::Denied)));
        let absent = Config::parse("[servers.local]\ncommand='wnk-does-not-exist'").unwrap();
        let why = absent.authorize("local", dir.path(), &none, |_| true).err().unwrap();
        assert_eq!(why.to_string(), "the program wnk-does-not-exist was not found");
        first.authorize("local", dir.path(), &none, |launch| trust.remember(launch).is_ok()).unwrap();
        assert!(!std::fs::read_to_string(&file).unwrap().contains("secret-value"));
        let check = |config: &Config, folder: &Path| {
            config.authorize("local", folder, &none, |l| Trust::at(file.clone()).allows(l)).is_ok()
        };
        assert!(check(&first, dir.path()));
        assert!(!check(&cfg("b"), dir.path()));
        assert!(!check(&first, dir.path().parent().unwrap()));
    }
}
