//! Small things the rest of the crate is built with, and a host may use too.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

/// For a program that is started with no console window of its own: a host with windows starts it.
#[cfg(windows)]
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// What is called once, when something is cancelled.
type Tell = Box<dyn FnOnce() + Send>;

/// Stops a turn from another thread: what reads a stream or runs a command
/// looks at it, and what waits in a way of its own is told.
#[derive(Clone, Default)]
pub struct Cancel {
    flag: Arc<AtomicBool>,
    // All steps in this turn may reuse connections. Other turns need their own
    // pool so stopping a blocked read here leaves their streams alone.
    http: Arc<OnceLock<ureq::Agent>>,
    told: Arc<Mutex<Vec<Tell>>>,
}

impl std::fmt::Debug for Cancel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cancel").field("cancelled", &self.is_cancelled()).finish()
    }
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        if let Some(agent) = self.http.get() {
            agent.clone().shutdown();
        }
        // Taken out first: one of them may be dropped with what would lock this again.
        let told = std::mem::take(&mut *lock(&self.told));
        told.into_iter().for_each(|tell| tell());
    }

    /// Call `tell` when it is cancelled, or now if it already is: for what sleeps until then
    /// and cannot look. Kept until it is cancelled or dropped, so one for each wait is enough.
    pub fn on_cancel(&self, tell: impl FnOnce() + Send + 'static) {
        let mut told = lock(&self.told);
        if self.is_cancelled() {
            drop(told);
            tell();
        } else {
            told.push(Box::new(tell));
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    pub(crate) fn http_agent(&self, create: impl FnOnce() -> ureq::Agent) -> &ureq::Agent {
        self.http.get_or_init(create)
    }

    /// What is set once it is cancelled: for a host that stops what it runs
    /// in a way of its own.
    pub fn flag(&self) -> Arc<AtomicBool> {
        self.flag.clone()
    }
}

/// How long something took: `0.9s`, `24s`, `2m 05s`.
pub fn took(time: Duration) -> String {
    match time.as_secs() {
        seconds if seconds < 10 => format!("{:.1}s", time.as_secs_f64()),
        seconds if seconds < 60 => format!("{seconds}s"),
        seconds => format!("{}m {:02}s", seconds / 60, seconds % 60),
    }
}

/// What `mutex` holds, also after a thread that held it panicked.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `text`, cut to `max` characters with `…` where it was cut.
pub fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut short: String = text.chars().take(max).collect();
    short.push('…');
    short
}

/// `text` with every `${NAME}` replaced by what `variable` says `NAME`
/// holds; nothing where it holds nothing. What is not closed stands as it is.
pub fn expand(text: &str, variable: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        let Some(end) = rest[start + 2..].find('}') else { break };
        out.push_str(&rest[..start]);
        out.push_str(&variable(rest[start + 2..start + 2 + end].trim()).unwrap_or_default());
        rest = &rest[start + 2 + end + 1..];
    }
    out.push_str(rest);
    out
}

/// `bytes` in base64, as images are sent to models.
pub fn base64(bytes: &[u8]) -> String {
    const LETTERS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let (a, b, c) = (chunk[0] as u32, *chunk.get(1).unwrap_or(&0) as u32, *chunk.get(2).unwrap_or(&0) as u32);
        let joined = (a << 16) | (b << 8) | c;
        for (ix, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if ix <= chunk.len() {
                out.push(LETTERS[((joined >> shift) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The media type of the image at `path`, by its extension.
pub fn media_type(path: &Path) -> &'static str {
    match path.extension().and_then(|extension| extension.to_str()).map(str::to_ascii_lowercase).as_deref() {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => "image/png",
    }
}

/// `path` as it is shown where the agent works in `workspace`: from there
/// if it is inside, else from `~`. A path may be said as the disk has it
/// (`tools::resolve_path`) where the workspace is reached through a link
/// (on macOS, everything under `/tmp` and `/var`): it is inside all the same.
pub(crate) fn short_path(path: &str, workspace: Option<&Path>) -> String {
    let inside = |folder: &Path| {
        let rest = Path::new(path).strip_prefix(folder).ok().filter(|rest| !rest.as_os_str().is_empty())?;
        Some(rest.to_string_lossy().into_owned())
    };
    // Asking the disk is kept for the path that is not under the folder as it was written.
    let shown = workspace.and_then(|folder| inside(folder).or_else(|| inside(&folder.canonicalize().ok()?)));
    if let Some(shown) = shown {
        return shown;
    }
    let Some(home) = dirs::home_dir() else { return path.to_string() };
    match Path::new(path).strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.to_string_lossy()),
        Err(_) => path.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_waits_for_a_stop_is_told_once_also_when_it_asks_late() {
        let cancel = Cancel::new();
        let (tx, told) = std::sync::mpsc::channel();
        let early = tx.clone();
        cancel.clone().on_cancel(move || early.send("early").unwrap());
        assert!(told.try_recv().is_err());
        cancel.cancel();
        cancel.cancel();
        cancel.on_cancel(move || tx.send("late").unwrap());
        assert_eq!(told.iter().collect::<Vec<_>>(), ["early", "late"]);
    }

    #[test]
    fn texts_are_cut_filled_in_and_made_base64() {
        assert_eq!(cut("abcdef", 3), "abc…");
        assert_eq!(cut("abc", 3), "abc");
        let variable = |name: &str| (name == "KEY").then(|| "secret".to_string());
        assert_eq!(expand("Bearer ${KEY}", &variable), "Bearer secret");
        assert_eq!(expand("${NONE}/v1 ${open", &variable), "/v1 ${open");
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(media_type(Path::new("a.JPG")), "image/jpeg");
        assert_eq!(media_type(Path::new("shot")), "image/png");
        let work = Path::new("work").join("repo");
        let inside = work.join("src").join("lib.rs");
        let shown = short_path(&inside.to_string_lossy(), Some(&work));
        assert_eq!(shown, Path::new("src").join("lib.rs").to_string_lossy());
        let cancel = Cancel::new();
        let other = cancel.clone();
        other.cancel();
        assert!(cancel.is_cancelled());
        let times = [840, 24_000, 125_000].map(|millis| took(Duration::from_millis(millis)));
        assert_eq!(times, ["0.8s", "24s", "2m 05s"]);
    }
}
