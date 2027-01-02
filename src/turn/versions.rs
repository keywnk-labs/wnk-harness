//! Record what the model actually read, including the rest of a paged file.
//! Keep only fingerprints in history and strip them before sending messages.
use crate::util::lock;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub(super) const FIELD: &str = "_wnk_versions";
type DigestMap = HashMap<PathBuf, [u8; 32]>;
#[derive(Default)]
struct State {
    known: DigestMap,
    changes: DigestMap,
}
#[derive(Default)]
pub(super) struct Versions(Mutex<State>);

impl Versions {
    pub fn restore(&self, messages: &[Value]) {
        let mut state = lock(&self.0);
        for entry in messages.iter().filter_map(|m| m.get(FIELD)) {
            if let Ok(found) = serde_json::from_value::<DigestMap>(entry.clone()) {
                state.known.extend(found);
            }
        }
    }
    pub fn annotate(&self, message: &mut Value) {
        let changes = std::mem::take(&mut lock(&self.0).changes);
        if !changes.is_empty() {
            message[FIELD] = serde_json::json!(changes);
        }
    }
    pub fn observe(&self, path: PathBuf, digest: [u8; 32]) {
        let mut state = lock(&self.0);
        state.known.insert(path.clone(), digest);
        state.changes.insert(path, digest);
    }
    pub fn write(&self, path: &Path, text: &str, save: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
        let expected = lock(&self.0).known.get(path).copied();
        if let Some(expected) = expected {
            use std::io::Read;
            let mut hasher = Sha256::new();
            let current = std::fs::File::open(path).and_then(|mut file| {
                let mut buffer = [0; 16384];
                loop {
                    let n = file.read(&mut buffer)?;
                    if n == 0 {
                        return Ok(());
                    }
                    hasher.update(&buffer[..n]);
                }
            });
            anyhow::ensure!(
                current.is_ok() && hasher.finalize()[..] == expected,
                "Stale read: {} changed or disappeared. Read it again before writing.",
                path.display()
            );
        }
        save()?;
        self.observe(path.to_owned(), Sha256::digest(text.as_bytes()).into());
        Ok(())
    }
}
