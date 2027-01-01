//! Resolve variables only for selected servers, and leave it to the host whether one may run.
//!
//! A host allows a server in two steps: [Config::resolve] says what would start or be reached
//! ([Launch]), and [Pending::allow] is the host's word that it may. What needs the user is the
//! host's rule. An approval that is kept binds the program or the address, the arguments, the
//! folder and the settings as they are written, and never the value of a variable: a credential
//! that is renewed is no new question.

use super::{Config, Error, Server};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// What a server would start or reach. Safe to show: the names of its variables, no value.
pub struct Launch<'a> {
    pub name: &'a str,
    /// From the file of a project, which someone else may have written.
    pub project: bool,
    pub target: Target<'a>,
    /// Where a program runs, and the project that a project's entry belongs to.
    pub folder: &'a Path,
    /// The environment variables a program is given, or the headers an address is sent.
    pub variables: Vec<&'a str>,
    fingerprint: &'a str,
}

pub enum Target<'a> {
    Program { program: &'a Path, args: &'a [String] },
    Url(&'a str),
}

/// Persistent approvals contain only digests. The host selects the trusted store, outside the project.
/// The file is read when the first server is asked about, and once for all of them.
pub struct Trust {
    path: PathBuf,
    known: OnceLock<BTreeSet<String>>,
}

impl Trust {
    pub fn at(path: PathBuf) -> Self {
        Self { path, known: OnceLock::new() }
    }
    fn read(&self) -> BTreeSet<String> {
        std::fs::read(&self.path).ok().and_then(|data| serde_json::from_slice(&data).ok()).unwrap_or_default()
    }
    pub fn allows(&self, launch: &Launch<'_>) -> bool {
        self.known.get_or_init(|| self.read()).contains(launch.fingerprint)
    }
    pub fn remember(&mut self, launch: &Launch<'_>) -> Result<(), Error> {
        // Read anew: another CLI may have kept an approval since.
        let mut entries = self.read();
        entries.insert(launch.fingerprint.to_owned());
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir).map_err(Error::Trust)?;
        }
        let data = serde_json::to_vec(&entries).map_err(|error| Error::Trust(error.into()))?;
        std::fs::write(&self.path, data).map_err(Error::Trust)?;
        self.known = OnceLock::from(entries);
        Ok(())
    }
}

pub(super) type Variables = BTreeMap<String, String>;

/// The values of the environment variables that the settings refer to, longest first. Only
/// these are credentials: a value written in the settings is one the user chose to show there.
/// Never derive Debug.
#[derive(Clone, Default, PartialEq)]
pub(super) struct Secrets(Vec<String>);

/// A shorter value is no credential, and text that happens to hold it would lose its meaning.
const SECRET_MIN: usize = 8;

impl Secrets {
    pub(super) fn credential(&mut self, token: String) {
        self.0.push(token);
        self.0.sort_by_key(|s| std::cmp::Reverse(s.len()));
    }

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

/// A connection plan that the host allowed. No program runs until the caller connects.
#[derive(PartialEq)]
pub struct Authorized {
    pub(super) name: String,
    pub(super) server: Server,
    /// The program of a local server.
    pub(super) program: Option<PathBuf>,
    pub(super) folder: PathBuf,
    pub(super) variables: Variables,
    pub(super) secrets: Secrets,
}

/// A server with its variables resolved, which the host has not allowed yet. Nothing has run.
pub struct Pending {
    plan: Authorized,
    fingerprint: String,
}

impl Pending {
    pub fn launch(&self) -> Launch<'_> {
        let Authorized { name, server, program, folder, .. } = &self.plan;
        let (target, given) = match (program, &server.url) {
            (Some(program), _) => (Target::Program { program, args: &server.args }, &server.env),
            (None, url) => (Target::Url(url.as_deref().unwrap_or_default()), &server.headers),
        };
        Launch {
            name,
            project: server.from_project(),
            target,
            folder,
            variables: given.keys().map(String::as_str).collect(),
            fingerprint: &self.fingerprint,
        }
    }

    /// The host says that this server may run or be reached: the user agreed, or the host asks
    /// nobody about a server of this kind.
    pub fn allow(self) -> Authorized {
        self.plan
    }
}

impl Config {
    /// Explicitly select a server. For automatic selection check [Server::enabled] first.
    /// `variable` says what an environment variable holds, as `std::env::var` does.
    pub fn resolve(
        &self,
        name: &str,
        folder: &Path,
        variable: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Pending, Error> {
        let unusable = || self.rejected().get(name).map_or(Error::Unknown, |why| Error::Invalid(why.clone()));
        let (name, server) = self.servers().get_key_value(name).ok_or_else(unusable)?;
        let mut secrets = Secrets::default();
        let written = if server.command.is_some() { &server.env } else { &server.headers };
        let variables = secrets.expand(written, variable)?;
        let lost = |error: std::io::Error| Error::Program(format!("the working directory is not usable: {error}"));
        let folder = folder.canonicalize().map_err(lost)?;
        let program = match &server.command {
            Some(command) => {
                let missing = || Error::Program(format!("the program {command} was not found"));
                let found = which::which_in(command, std::env::var_os("PATH"), &folder).map_err(|_| missing())?;
                Some(std::path::absolute(found).map_err(|_| missing())?)
            }
            None => None,
        };
        // What the user is asked about, as it is written: the value of a variable is not part of it.
        let identity =
            (name, server.from_project(), &server.command, &program, &server.args, &server.url, &folder, written);
        let fingerprint = crate::util::base64(&Sha256::digest(serde_json::to_vec(&identity).unwrap_or_default()));
        let plan = Authorized { name: name.clone(), server: server.clone(), program, folder, variables, secrets };
        Ok(Pending { plan, fingerprint })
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
        let mut trust = Trust::at(file.clone());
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
        let absent = Config::parse("[servers.local]\ncommand='wnk-does-not-exist'").unwrap();
        let why = absent.resolve("local", dir.path(), &none).err().unwrap();
        assert_eq!(why.to_string(), "the program wnk-does-not-exist was not found");
        let pending = first.resolve("local", dir.path(), &none).unwrap();
        assert!(!trust.allows(&pending.launch()));
        trust.remember(&pending.launch()).unwrap();
        assert!(!std::fs::read_to_string(&file).unwrap().contains("secret-value"));
        let check = |config: &Config, folder: &Path| {
            Trust::at(file.clone()).allows(&config.resolve("local", folder, &none).unwrap().launch())
        };
        assert!(check(&first, dir.path()));
        assert!(!check(&cfg("b"), dir.path()));
        assert!(!check(&first, dir.path().parent().unwrap()));
    }

    #[test]
    fn a_renewed_credential_is_no_new_question_and_an_address_can_be_asked_about() {
        let dir = crate::test_temp::case();
        let mut trust = Trust::at(dir.path().join("trust.json"));
        let config =
            Config::parse("[servers.docs]\nurl='https://example.org/mcp'\nheaders={Authorization='Bearer ${TOKEN}'}")
                .unwrap();
        let with = |token: &'static str| config.resolve("docs", dir.path(), &move |_| Some(token.to_owned())).unwrap();
        let first = with("first-credential");
        let launch = first.launch();
        assert!(matches!(launch.target, Target::Url("https://example.org/mcp")));
        assert_eq!(launch.variables, ["Authorization"]);
        trust.remember(&launch).unwrap();
        assert!(trust.allows(&with("second-credential").launch()));
    }
}
