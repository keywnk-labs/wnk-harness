//! An undo stack owned by a thread. Only native writes enter this path.
//! Keep the original bytes separate from the model's transcript.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use serde::{Deserialize, Serialize};

use super::ThreadStore;
use crate::tools::resolve_path;

#[derive(Serialize, Deserialize)]
struct Change {
    path: PathBuf,
    created: bool,
    /// Rollback only needs to know whether the file still holds what the tool wrote.
    after: Fingerprint,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Fingerprint {
    len: usize,
    fnv1a: u64,
}

impl Fingerprint {
    /// Written out here because the record outlives the process: the
    /// standard hasher may change between Rust releases.
    fn of(bytes: &[u8]) -> Self {
        let fnv1a = bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash: u64, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
        Self { len: bytes.len(), fnv1a }
    }
}

fn entries(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    let listing = match fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(paths),
        Err(e) => return Err(e.into()),
    };
    for entry in listing {
        let path = entry?.path();
        if path.extension().is_some_and(|s| s == "json")
            && path.file_stem().and_then(|s| s.to_str()?.parse::<usize>().ok()).is_some()
        {
            paths.push(path);
        }
    }
    paths.sort_unstable();
    Ok(paths)
}

fn discard(record: &Path) -> std::io::Result<()> {
    fs::remove_file(record)?;
    let _ = fs::remove_file(record.with_extension("before"));
    Ok(())
}

pub(super) fn forget(dir: &Path) {
    if let Ok(records) = entries(dir) {
        for record in records {
            let _ = discard(&record);
        }
        let _ = fs::remove_dir(dir);
    }
}

impl ThreadStore {
    fn checkpoint_dir(&self, id: &str) -> anyhow::Result<PathBuf> {
        Ok(self.file_of(id)?.with_extension("checkpoints"))
    }

    /// Paths in write order. Rollback starts at the end.
    pub fn checkpoints(&self, id: &str) -> anyhow::Result<Vec<PathBuf>> {
        entries(&self.checkpoint_dir(id)?)?
            .iter()
            .map(|record| {
                let change: Change = serde_json::from_slice(&fs::read(record)?)?;
                Ok(change.path)
            })
            .collect()
    }

    pub(crate) fn write_file(&self, id: &str, path: &Path, text: &str) -> anyhow::Result<()> {
        let dir = self.checkpoint_dir(id)?;
        if let Ok(meta) = fs::symlink_metadata(path) {
            ensure!(meta.is_file(), "Expected a regular file");
        }
        let original = match fs::read(path) {
            Ok(bytes) if bytes == text.as_bytes() => return Ok(()),
            Ok(bytes) => Some(bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        fs::create_dir_all(&dir)?;
        let index = entries(&dir)?.len() + 1;
        let record = dir.join(format!("{index:010}.json"));
        let change =
            Change { path: path.to_owned(), created: original.is_none(), after: Fingerprint::of(text.as_bytes()) };
        // Reserve the slot before writing either side. A concurrent writer must never reuse it.
        let mut file = fs::File::create_new(&record)?;
        let write = || -> anyhow::Result<()> {
            if let Some(bytes) = &original {
                fs::write(record.with_extension("before"), bytes)?;
            }
            file.write_all(&serde_json::to_vec(&change)?)?;
            drop(file);
            if change.created {
                fs::File::create_new(path)?.write_all(text.as_bytes())?;
            } else {
                fs::write(path, text)?;
            }
            Ok(())
        };
        if let Err(error) = write() {
            // Preserve the original bytes if the OS reports a partial write.
            if fs::read(path).ok() == original {
                let _ = discard(&record);
            }
            return Err(error);
        }
        Ok(())
    }

    /// Undo one local write. Refuse to overwrite edits made after the tool ran.
    pub fn rollback(&self, id: &str, workspace: &Path) -> anyhow::Result<PathBuf> {
        self.rollback_expected(id, workspace, None)
    }

    pub(crate) fn rollback_expected(
        &self,
        id: &str,
        workspace: &Path,
        expected: Option<&Path>,
    ) -> anyhow::Result<PathBuf> {
        let _writer = self.writer(id)?;
        let record = entries(&self.checkpoint_dir(id)?)?.pop().context("No checkpoint to restore")?;
        let change: Change = serde_json::from_slice(&fs::read(&record)?)?;
        let path = change.path;
        ensure!(expected.is_none_or(|p| p == path), "The checkpoint changed");
        let root = resolve_path(".", &std::path::absolute(workspace)?);
        let current = resolve_path(path.to_str().context("Invalid checkpoint path")?, &root);
        ensure!(current == path && path.starts_with(&root), "Select the original workspace for {}", path.display());
        ensure!(fs::symlink_metadata(&path)?.is_file(), "Expected a regular file");
        ensure!(
            Fingerprint::of(&fs::read(&path)?) == change.after,
            "{} changed since the checkpoint. No files restored.",
            path.display()
        );
        if change.created {
            fs::remove_file(&path)?;
        } else {
            fs::write(&path, fs::read(record.with_extension("before"))?)?;
        }
        discard(&record)?;
        Ok(path)
    }
}

#[test]
fn rollback_restores_binary_bytes_and_forget_removes_snapshots() {
    let root = crate::test_temp::path("checkpoint");
    let store = ThreadStore::at(root.join("threads"));
    store.append("test", &serde_json::json!({"role":"system"})).unwrap();
    let path = resolve_path("file", &root);
    fs::write(&path, [255, 0, 2]).unwrap();
    store.write_file("test", &path, "changed").unwrap();
    store.write_file("test", &path, "changed").unwrap();
    assert_eq!(store.checkpoints("test").unwrap(), std::slice::from_ref(&path));
    store.rollback("test", &root).unwrap();
    assert_eq!(fs::read(&path).unwrap(), [255, 0, 2]);
    store.write_file("test", &path, "new").unwrap();
    store.remove("test");
    assert!(!store.checkpoint_dir("test").unwrap().exists());
}
