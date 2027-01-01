//! One writer per conversation, even when two hosts share the same directory.
//! The transcript itself is replaced during repairs, so lock a separate file.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde_json::Value;

use super::ThreadStore;

pub(crate) struct Writer<'a> {
    store: &'a ThreadStore,
    id: &'a str,
    pub(super) path: PathBuf,
    _lock: File,
}

impl ThreadStore {
    /// Acquire before loading anything a turn might change. Never wait for a
    /// writer: that turn could be waiting for an answer from the same host.
    pub(crate) fn writer<'a>(&'a self, id: &'a str) -> anyhow::Result<Writer<'a>> {
        let path = self.file_of(id)?;
        fs::create_dir_all(&self.dir).with_context(|| format!("cannot create {}", self.dir.display()))?;
        let lock = match claim(&path.with_extension("jsonl.lock")) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                bail!(trf!(
                    "Conversation {id} is busy. Try again when the current turn ends.",
                    "對話 {id} 忙碌中。請等目前回合結束後再試。"
                ))
            }
            Err(error) => return Err(error).with_context(|| format!("cannot lock {}", path.display())),
        };
        Ok(Writer { store: self, id, path, _lock: lock })
    }
}

#[cfg(windows)]
fn claim(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    // Denying all sharing makes the open exclusive. The OS removes the file
    // when the last handle closes, including when the process terminates.
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(path)
        .map_err(|error| match error.raw_os_error() {
            Some(ERROR_SHARING_VIOLATION) => io::ErrorKind::WouldBlock.into(),
            _ => error,
        })
}

#[cfg(not(windows))]
fn claim(path: &Path) -> io::Result<File> {
    let file = File::options().read(true).write(true).create(true).truncate(false).open(path)?;
    file.try_lock()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // A previous owner may have unlinked this file between open and
        // try_lock. Do not use a lock that no longer covers this name.
        if file.metadata()?.nlink() == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
    }
    Ok(file)
}

#[cfg(unix)]
impl Drop for Writer<'_> {
    fn drop(&mut self) {
        // All writes are complete. Unlink before unlocking to avoid
        // deleting the next writer's lock.
        let _ = fs::remove_file(self.path.with_extension("jsonl.lock"));
    }
}

impl Writer<'_> {
    pub(crate) fn load(&self) -> anyhow::Result<Vec<Value>> {
        let (messages, repair) = self.store.snapshot(self.id)?;
        if repair {
            self.rewrite(&messages)?;
        }
        Ok(messages)
    }

    pub(crate) fn append(&self, message: &Value) -> anyhow::Result<()> {
        let mut file = File::options()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("cannot write {}", self.path.display()))?;
        // Readers can inspect the thread during a turn. Append a complete line at once.
        let mut line = serde_json::to_vec(crate::llm::images::for_history(message).as_ref())?;
        line.push(b'\n');
        file.write_all(&line).with_context(|| format!("cannot write {}", self.path.display()))
    }

    pub(super) fn replace(&self, messages: &[Value]) -> anyhow::Result<()> {
        let _ = fs::remove_file(self.path.with_extension("context.json"));
        self.rewrite(messages)
    }

    /// Refresh the system message or repair the tail without changing earlier turns.
    /// No way into the file keeps a picture, so what is read from it has none.
    pub(crate) fn rewrite(&self, messages: &[Value]) -> anyhow::Result<()> {
        let mut text = Vec::new();
        for message in messages {
            serde_json::to_writer(&mut text, crate::llm::images::for_history(message).as_ref())?;
            text.push(b'\n');
        }
        let beside = self.path.with_extension("jsonl.tmp");
        fs::write(&beside, text).with_context(|| format!("cannot write {}", beside.display()))?;
        fs::rename(&beside, &self.path).with_context(|| format!("cannot write {}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::threads::new_thread_id;
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn only_one_writer_per_conversation_but_snapshots_and_other_threads_still_work() {
        let dir = crate::test_temp::path("writers");
        let store = ThreadStore::at(&dir);
        let other = ThreadStore::at(&dir);
        let id = new_thread_id();
        let writer = store.writer(&id).unwrap();
        let first = [
            json!({"role":"system","content":"system"}),
            json!({"role":"user","content":"one"}),
            json!({"role":"assistant","content":"done"}),
        ];
        writer.replace(&first).unwrap();
        let prompt = json!({"role":"user","content":"two"});
        writer.append(&prompt).unwrap();
        let error = other.append(&id, &prompt).unwrap_err().to_string();
        assert!(error.contains("busy"), "{error}");
        assert!(other.replace(&id, &first).is_err());
        assert_eq!(other.load(&id).unwrap().last(), Some(&prompt));
        assert_eq!(other.turns(&id).unwrap().len(), 1);
        let child = other.fork(&id, 1).unwrap();
        assert_eq!(other.load(&child).unwrap(), first);
        drop(writer);
        assert!(!dir.join(format!("{id}.jsonl.lock")).exists());
        other.append(&id, &json!({"role":"assistant","content":"second"})).unwrap();
        assert_eq!(store.turns(&id).unwrap().len(), 2);
    }

    #[test]
    fn pruning_removal_and_rollback_leave_an_active_thread_and_its_files_alone() {
        let root = crate::test_temp::path("protected-thread");
        let dir = root.join("threads");
        let store = ThreadStore::at(&dir);
        let id = new_thread_id();
        let writer = store.writer(&id).unwrap();
        writer.append(&json!({"role":"system"})).unwrap();
        let path = crate::tools::resolve_path("created", &root);
        store.write_file(&id, &path, "new").unwrap();
        let tmp = dir.join(format!("{id}.context.json.tmp"));
        fs::write(&tmp, "notes").unwrap();
        assert!(store.rollback(&id, &root).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        store.remove(&id);
        store.prune(Duration::ZERO);
        assert!(tmp.exists());
        assert_eq!(writer.load().unwrap().len(), 1);
        drop(writer);
        store.rollback(&id, &root).unwrap();
        assert!(!path.exists());
        store.prune(Duration::ZERO);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    }

    #[test]
    fn a_torn_tail_is_only_repaired_by_the_current_writer() {
        let dir = crate::test_temp::path("writer-repair");
        let store = ThreadStore::at(&dir);
        let id = new_thread_id();
        let writer = store.writer(&id).unwrap();
        writer.append(&json!({"role":"system"})).unwrap();
        File::options().append(true).open(&writer.path).unwrap().write_all(b"{").unwrap();
        let before = fs::read(&writer.path).unwrap();
        assert!(store.load(&id).is_err());
        assert_eq!(fs::read(&writer.path).unwrap(), before);
        assert_eq!(writer.load().unwrap(), [json!({"role":"system"})]);
        assert_eq!(fs::read(&writer.path).unwrap(), before[..before.len() - 1]);
    }

    #[test]
    fn an_abandoned_lock_file_cannot_block_a_new_writer() {
        let dir = crate::test_temp::path("writer-crash");
        let store = ThreadStore::at(&dir);
        let id = new_thread_id();
        let path = dir.join(format!("{id}.jsonl.lock"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, "").unwrap();
        store.append(&id, &json!({"role":"system"})).unwrap();
        assert!(!path.exists());
    }
}
