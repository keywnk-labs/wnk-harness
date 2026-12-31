//! A private directory per test. Helpers can return paths, stores and managers
//! without having to pass a temporary directory guard through the whole fixture.

use std::cell::OnceCell;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const OWNER: &str = ".owner";

/// Drop the lock before the directory so Windows can remove the file.
pub struct Case {
    owner: Option<File>,
    dir: PathBuf,
}

impl Case {
    pub fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Case {
    fn drop(&mut self) {
        self.owner.take();
        // On Windows a child process may briefly retain its working directory
        // after it was stopped. Never delay a successful cleanup.
        let start = Instant::now();
        loop {
            match fs::remove_dir_all(&self.dir) {
                Ok(()) => return,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                Err(_) if cfg!(windows) && start.elapsed() < Duration::from_secs(3) => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
        // A partial removal may have taken the marker. Keep the remainder
        // eligible for the next sweep.
        let _ = File::create_new(self.dir.join(OWNER));
    }
}

/// For benchmarks and fixtures with an explicit lifetime.
pub fn case() -> Case {
    static CLEAN: Once = Once::new();
    let root = std::env::temp_dir().join("wnk-harness").join("tests");
    fs::create_dir_all(&root).unwrap();
    CLEAN.call_once(|| sweep(&root, DAY));
    let dir = tempfile::Builder::new().prefix("case-").tempdir_in(root).unwrap();
    let owner = File::create_new(dir.path().join(OWNER)).unwrap();
    owner.lock().unwrap();
    Case { owner: Some(owner), dir: dir.keep() }
}

thread_local! { static CASE: OnceCell<Arc<Case>> = const { OnceCell::new() }; }

/// The test thread owns the parent, even when an assertion unwinds.
pub fn path(name: impl AsRef<Path>) -> PathBuf {
    CASE.with(|slot| slot.get_or_init(|| Arc::new(case())).path().join(name))
}

/// A background worker can outlive the test that created its files.
pub fn hold() -> Option<Arc<Case>> {
    CASE.with(|slot| slot.get().cloned())
}

// A killed test never runs destructors. Leave other processes' fixtures alone.
fn sweep(root: &Path, age: Duration) {
    let Ok(entries) = fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with("case-") || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(owner) = File::options().read(true).write(true).open(entry.path().join(OWNER)) else { continue };
        let modified = owner.metadata().and_then(|m| m.modified());
        if modified.is_ok_and(|t| t.elapsed().is_ok_and(|d| d >= age)) && owner.try_lock().is_ok() {
            drop(owner);
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_test_thread_takes_its_files_with_it_even_on_panic() {
        let (send, receive) = std::sync::mpsc::channel();
        let result = std::thread::spawn(move || {
            let file = path("example");
            fs::write(&file, "test").unwrap();
            send.send(file).unwrap();
            panic!("failed assertion");
        })
        .join();
        assert!(result.is_err());
        assert!(!receive.recv().unwrap().exists());
    }

    #[test]
    fn a_worker_can_finish_after_the_test_thread() {
        let (file, worker) = std::thread::spawn(|| {
            let file = path("worker");
            fs::write(&file, "data").unwrap();
            (file, hold())
        })
        .join()
        .unwrap();
        assert!(file.exists());
        drop(worker);
        assert!(!file.exists());
    }

    #[test]
    fn only_old_unlocked_cases_are_swept() {
        let root = case();
        let abandoned = root.path().join("case-abandoned");
        let other = root.path().join("case-unmarked");
        fs::create_dir(&abandoned).unwrap();
        fs::create_dir(&other).unwrap();
        let active = File::create_new(abandoned.join(OWNER)).unwrap();
        active.lock().unwrap();
        sweep(root.path(), Duration::ZERO);
        assert!(abandoned.exists());
        drop(active);
        sweep(root.path(), DAY);
        assert!(abandoned.exists());
        sweep(root.path(), Duration::ZERO);
        assert!(!abandoned.exists());
        assert!(other.exists());
    }
}
