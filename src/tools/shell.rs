//! The `shell` tool, and how it runs a command line. A host that has a
//! way of its own (one that knows its shells, or what it may not start)
//! gives a [`ShellRunner`]; [`StdShell`] is what there is without one.

mod sandbox;
pub use sandbox::SandboxShell;

use std::io::{PipeWriter, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Context;
use serde_json::{Value, json};

use super::tool::{
    AgentTool, OUTPUT_CHAR_CAP, PREVIEW_MAX_CHARS, ToolContext, ToolOutcome, ToolPlan, str_arg, truncate_head_tail,
};
use crate::Action;
use crate::util::{cut, lock};

/// Default and maximum shell command timeout in seconds.
const SHELL_DEFAULT_TIMEOUT_SECS: u64 = 120;
const SHELL_MAX_TIMEOUT_SECS: u64 = 600;

/// How often a running command is looked at.
const POLL: Duration = Duration::from_millis(15);
/// How long the pipes are waited for to close once all that the command
/// printed was read: what it started in the background may print a little
/// more, and hold them open for as long as it runs.
const PIPE_GRACE: Duration = Duration::from_millis(300);
/// Bytes kept from each of stdout and stderr.
const OUTPUT_LIMIT: usize = 256 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellOutput {
    pub stdout: String,
    pub stderr: String,
    /// `None`: it did not end by itself.
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    /// The turn was stopped while it ran.
    pub stopped: bool,
    pub duration: Duration,
}

impl ShellOutput {
    pub fn success(&self) -> bool {
        !self.timed_out && !self.stopped && self.exit_code == Some(0)
    }
}

impl ToolContext<'_> {
    /// Only an approved command creates the folder. Each child gets its own
    /// environment so concurrent conversations never change the host's temp path.
    pub fn shell_env(&self) -> anyhow::Result<Vec<(String, String)>> {
        let Some(dir) = self.temp_dir else { return Ok(Vec::new()) };
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.recursive(true).create(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        let path = dir.to_str().context("temporary folder is not valid UTF-8")?;
        Ok(["TEMP", "TMP", "TMPDIR"].into_iter().map(|key| (key.into(), path.into())).collect())
    }
}

/// A live chunk and the pipe it came from (true for stderr).
pub type Output<'a> = dyn FnMut(bool, String) + 'a;

pub trait ShellRunner: Send + Sync {
    /// Run in `ctx.workspace` with `ctx.shell_env()?` and stop the process tree
    /// on timeout or when `ctx.cancel` is cancelled. Give `output`, if there is one, what the
    /// command prints as it arrives. The whole of it is in the result too.
    fn run(
        &self,
        command: &str,
        ctx: &ToolContext<'_>,
        timeout: Duration,
        output: Option<&mut Output<'_>>,
    ) -> anyhow::Result<ShellOutput>;
}

/// PowerShell on Windows, `sh` elsewhere, with nothing but the standard library.
pub struct StdShell;

impl ShellRunner for StdShell {
    fn run(
        &self,
        command: &str,
        ctx: &ToolContext<'_>,
        timeout: Duration,
        output: Option<&mut Output<'_>>,
    ) -> anyhow::Result<ShellOutput> {
        run_command(shell_command(command), ctx, timeout, output)
    }
}

impl StdShell {
    pub(crate) fn run_with_input(
        command: &str,
        ctx: &ToolContext<'_>,
        mut input: Vec<u8>,
    ) -> anyhow::Result<ShellOutput> {
        #[cfg(windows)]
        let command = &format!("[Console]::InputEncoding=[Text.UTF8Encoding]::new($false); {command}");
        input.push(b'\n');
        run_process(shell_command(command), ctx, Duration::from_secs(30), None, Some(input), false)
    }
}

pub(crate) fn run_command(
    cmd: Command,
    ctx: &ToolContext<'_>,
    timeout: Duration,
    output: Option<&mut Output<'_>>,
) -> anyhow::Result<ShellOutput> {
    run_process(cmd, ctx, timeout, output, None, false)
}

fn run_process(
    mut cmd: Command,
    ctx: &ToolContext<'_>,
    timeout: Duration,
    mut output: Option<&mut Output<'_>>,
    input: Option<Vec<u8>>,
    job: bool,
) -> anyhow::Result<ShellOutput> {
    let started = Instant::now();
    #[cfg(not(windows))]
    anyhow::ensure!(!job, "Windows Job Objects require Windows");
    let live = output.is_some();
    let (stdout, stderr) = (Pipe::new(live)?, Pipe::new(live)?);
    cmd.current_dir(ctx.workspace)
        .envs(ctx.shell_env()?)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(stdout.writer.try_clone()?)
        .stderr(stderr.writer.try_clone()?);
    let mut child = cmd.spawn().context("failed to start the shell")?;
    // It holds the ends of the pipes that it gave the command.
    drop(cmd);

    // The Windows wrapper waits for stdin. It cannot see the user's command
    // until the kernel has accepted the process into the job.
    #[cfg(windows)]
    let guard = if job {
        match sandbox::attach(&child) {
            Ok(handle) => Some(handle),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e).context("Cannot assign the shell to a job");
            }
        }
    } else {
        None
    };
    if let Some(bytes) = input {
        let mut stdin = child.stdin.take().context("Expected piped stdin")?;
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        });
    }

    let (mut timed_out, mut stopped) = (false, false);
    let status = loop {
        if let Some(output) = output.as_deref_mut() {
            stdout.emit(false, output);
            stderr.emit(true, output);
        }
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if ctx.cancel.is_cancelled() {
            stopped = true;
        } else if started.elapsed() >= timeout {
            timed_out = true;
        }
        if stopped || timed_out {
            kill_tree(&mut child);
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(POLL);
    };
    #[cfg(windows)]
    drop(guard);
    let mut text = |pipe: Pipe, error: bool| {
        let kept = pipe.kept.clone();
        let result = pipe.read_so_far(PIPE_GRACE);
        if let Some(output) = output.as_deref_mut() {
            let chunk = lock(&kept).live(true);
            if !chunk.is_empty() {
                output(error, chunk);
            }
        }
        String::from_utf8_lossy(&result).into_owned()
    };
    Ok(ShellOutput {
        stdout: text(stdout, false),
        stderr: text(stderr, true),
        exit_code: status.and_then(|status| status.code()),
        timed_out,
        stopped,
        duration: started.elapsed(),
    })
}

/// The result of the `shell` tool without the elapsed time at its end, which
/// differs between runs that are otherwise the same.
pub(crate) fn without_duration(output: &str) -> &str {
    match output.rsplit_once(" · ") {
        Some((body, time)) if time.ends_with("s]") && !time.contains('\n') => body,
        _ => output,
    }
}

/// The `shell` tool: a command line, run by the host's [`ShellRunner`].
pub(super) struct ShellTool(pub(super) Arc<dyn ShellRunner>);

impl AgentTool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Run a shell command in the workspace folder (PowerShell on Windows, sh on Unix) and return stdout, stderr and exit code."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "Command line to execute." },
                "timeout_secs": { "type": "integer", "description": "Timeout in seconds (default 120, max 600)." }
            },
            "required": ["command"]
        })
    }

    fn describe(&self, args: &Value, _workspace: &Path) -> ToolPlan {
        let command = str_arg(args, "command").trim();
        let one_line = command.lines().next().unwrap_or_default();
        ToolPlan {
            summary: format!("Shell: {}", cut(one_line, 80)),
            detail: cut(command, PREVIEW_MAX_CHARS),
            action: Action::Run(command.to_string()),
        }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext<'_>) -> ToolOutcome {
        self.invoke(args, ctx, None)
    }
    fn execute_with(
        &self,
        args: &Value,
        ctx: &ToolContext<'_>,
        host: &mut dyn FnMut(super::ToolEvent) -> Option<String>,
    ) -> (ToolOutcome, Option<Vec<u8>>) {
        let mut output = |stderr, text| {
            host(super::ToolEvent::Output { stderr, text });
        };
        let result = self.invoke(args, ctx, Some(&mut output));
        (result, None)
    }
}
impl ShellTool {
    fn invoke(&self, args: &Value, ctx: &ToolContext<'_>, output: Option<&mut Output<'_>>) -> ToolOutcome {
        let command = str_arg(args, "command").trim();
        if command.is_empty() {
            return ToolOutcome::failed("Error: `command` is required.");
        }
        let timeout_secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .map_or(SHELL_DEFAULT_TIMEOUT_SECS, |s| s.clamp(1, SHELL_MAX_TIMEOUT_SECS));
        match self.0.run(command, ctx, Duration::from_secs(timeout_secs), output) {
            Ok(out) => {
                let combined = [out.stdout.trim_end(), out.stderr.trim_end()]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .replace("\r\n", "\n");
                let body = if combined.is_empty() {
                    "(no output)".to_string()
                } else {
                    truncate_head_tail(&combined, OUTPUT_CHAR_CAP)
                };
                let status = if out.stopped {
                    "[stopped]".to_string()
                } else if out.timed_out {
                    format!("[timed out after {timeout_secs}s]")
                } else {
                    format!("[exit code {} · {:.1}s]", out.exit_code.unwrap_or(-1), out.duration.as_secs_f32())
                };
                ToolOutcome { output: format!("{body}\n\n{status}"), failed: !out.success() }
            }
            Err(error) => ToolOutcome::failed(format!("Error starting shell: {error:#}")),
        }
    }
}

/// What a command prints into, read on a thread of its own.
struct Pipe {
    kept: Arc<Mutex<Kept>>,
    /// Hears that the mark was read, and is closed once the pipe is.
    news: mpsc::Receiver<()>,
    writer: PipeWriter,
    mark: Vec<u8>,
}

impl Pipe {
    /// `live`: what is read is also kept for who hears it as it arrives.
    fn new(live: bool) -> std::io::Result<Self> {
        static MADE: AtomicU64 = AtomicU64::new(0);
        // No command prints it by chance, nor by printing this file.
        let made = (std::process::id(), MADE.fetch_add(1, Ordering::Relaxed), SystemTime::now());
        let mark = format!("\0{made:?}\0").into_bytes();
        let (reader, writer) = std::io::pipe()?;
        let (kept, news) = read_pipe(reader, mark.clone(), live);
        Ok(Self { kept, news, writer, mark })
    }

    fn emit(&self, stderr: bool, output: &mut Output<'_>) {
        let chunk = lock(&self.kept).live(false);
        if !chunk.is_empty() {
            output(stderr, chunk)
        }
    }

    /// All that the command printed, once it ended: that is in the pipe
    /// before the mark, so it is here when the mark is, however late the
    /// thread that reads gets its turn. A process in the background can
    /// hold the pipe open: only what it prints within `grace` is taken.
    fn read_so_far(mut self, grace: Duration) -> Vec<u8> {
        // Refused only by a pipe that nobody reads any more, whose news are closed.
        let _ = self.writer.write_all(&self.mark);
        drop(self.writer);
        if self.news.recv().is_ok() {
            let _ = self.news.recv_timeout(grace);
        }
        lock(&self.kept).whole()
    }
}

/// Read a pipe on a thread of its own (so the command never waits to be
/// read): of more than [`OUTPUT_LIMIT`] bytes the start and the end
/// ([`Kept`]). The `mark` is told of once all before it is kept, and is not
/// kept itself.
fn read_pipe(
    mut pipe: impl Read + Send + 'static,
    mark: Vec<u8>,
    live: bool,
) -> (Arc<Mutex<Kept>>, mpsc::Receiver<()>) {
    let kept = Arc::new(Mutex::new(Kept::new(OUTPUT_LIMIT, live)));
    let (sender, news) = mpsc::channel();
    let shared = kept.clone();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        // What was read last, as far as the mark may have begun in it.
        let mut held: Vec<u8> = Vec::new();
        let mut marked = false;
        while let Ok(n) = pipe.read(&mut chunk) {
            if n == 0 {
                break;
            }
            held.extend_from_slice(&chunk[..n]);
            if let Some(at) = held.windows(mark.len()).position(|bytes| bytes == mark) {
                lock(&shared).take(&held[..at]);
                held.drain(..at + mark.len());
                marked = true;
                let _ = sender.send(());
            }
            // Keep only a prefix of the sentinel. Even a one-byte prompt can then stream immediately.
            let pending = if marked {
                0
            } else {
                (1..mark.len().min(held.len() + 1)).rev().find(|&n| held.ends_with(&mark[..n])).unwrap_or(0)
            };
            let sure = held.len() - pending;
            lock(&shared).take(&held[..sure]);
            held.drain(..sure);
        }
        lock(&shared).take(&held);
    });
    (kept, news)
}

/// What is kept of an output: its first half of the limit and its last,
/// since what a command says last (a summary, the error) matters as much
/// as how it began.
struct Kept {
    half: usize,
    head: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    /// How many bytes between the two were left out.
    left_out: usize,
    /// Somebody hears the output as it arrives: `pending` is what they were not given yet.
    live: bool,
    pending: Vec<u8>,
    sent: usize,
}

impl Kept {
    fn new(limit: usize, live: bool) -> Self {
        Self {
            half: limit / 2,
            head: Vec::new(),
            tail: Default::default(),
            left_out: 0,
            live,
            pending: Vec::new(),
            sent: 0,
        }
    }

    fn live(&mut self, ended: bool) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let mut end = self.pending.len();
        if !ended
            && let Err(e) = std::str::from_utf8(&self.pending)
            && e.error_len().is_none()
        {
            end = e.valid_up_to()
        }
        let mut text = String::from_utf8_lossy(&self.pending[..end]).into_owned();
        self.pending.drain(..end);
        self.sent += end;
        // Said once: from here on nothing more is kept to be given, so this is not reached again.
        if self.sent == OUTPUT_LIMIT {
            text.push_str("\n[Live output limit reached]\n");
        }
        text
    }

    fn take(&mut self, bytes: &[u8]) {
        if self.live {
            let n = bytes.len().min(OUTPUT_LIMIT.saturating_sub(self.sent + self.pending.len()));
            self.pending.extend_from_slice(&bytes[..n]);
        }
        let first = bytes.len().min(self.half - self.head.len());
        self.head.extend_from_slice(&bytes[..first]);
        self.tail.extend(&bytes[first..]);
        let over = self.tail.len().saturating_sub(self.half);
        self.tail.drain(..over);
        self.left_out += over;
    }

    fn whole(&mut self) -> Vec<u8> {
        let mut whole = std::mem::take(&mut self.head);
        if self.left_out > 0 {
            whole.extend_from_slice(format!("\n[... {} bytes left out ...]\n", self.left_out).as_bytes());
        }
        whole.extend(std::mem::take(&mut self.tail));
        whole
    }
}

/// No console window of its own: a host with windows starts it.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
fn shell_command(line: &str) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new("powershell");
    // Without this, redirected output uses the legacy code page.
    let script = format!("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; {line}");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script]).creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(not(windows))]
fn shell_command(line: &str) -> Command {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new("sh");
    // A group of its own, so that what it started can be stopped with it.
    cmd.args(["-c", line]).process_group(0);
    cmd
}

#[cfg(windows)]
fn kill_tree(child: &mut Child) {
    use std::os::windows::process::CommandExt;
    let _ = Command::new("taskkill")
        .args(["/T", "/F", "/PID", &child.id().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    let _ = child.kill();
}

#[cfg(not(windows))]
fn kill_tree(child: &mut Child) {
    let group = format!("-{}", child.id());
    let _ = Command::new("kill").args(["-KILL", "--", &group]).stdout(Stdio::null()).stderr(Stdio::null()).status();
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cancel;

    #[test]
    fn of_a_long_output_the_start_and_the_end_are_kept() {
        let mut short = Kept::new(10, false);
        short.take(b"abc");
        short.take(b"defg");
        assert_eq!(short.whole(), b"abcdefg");
        let mut long = Kept::new(10, false);
        for part in [&b"0123"[..], b"456789", b"abcdef", b"XYZ"] {
            long.take(part);
        }
        assert_eq!(
            String::from_utf8(long.whole()).unwrap(),
            "01234
[... 9 bytes left out ...]
efXYZ"
        );
    }

    #[test]
    fn output_is_kept_while_a_background_process_holds_the_pipe() {
        let mut pipe = Pipe::new(false).unwrap();
        let holder = pipe.writer.try_clone().unwrap();
        pipe.writer.write_all(b"started").unwrap();
        assert_eq!(pipe.read_so_far(Duration::from_millis(50)), b"started");
        drop(holder);
    }

    #[test]
    fn all_of_an_output_is_waited_for_however_late_it_is_read() {
        /// Gives a few bytes at a time, and only after the command ended.
        struct Late(std::io::PipeReader);
        impl Read for Late {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                std::thread::sleep(Duration::from_millis(20));
                self.0.read(&mut buffer[..7])
            }
        }
        let (reader, mut writer) = std::io::pipe().unwrap();
        // One that still holds the pipe: it does not close, so only the mark says that all is here.
        let holder = writer.try_clone().unwrap();
        let said = "a line that is read in many parts\n".repeat(4);
        writer.write_all(said.as_bytes()).unwrap();
        let mark = b"\0the mark\0".to_vec();
        let (kept, news) = read_pipe(Late(reader), mark.clone(), false);
        let read = Pipe { kept, news, writer, mark }.read_so_far(Duration::ZERO);
        assert_eq!(String::from_utf8(read).unwrap(), said);
        drop(holder);
    }

    #[test]
    fn live_output_can_stop_a_running_command_before_exit() {
        let case = crate::test_temp::case();
        let cancel = Cancel::new();
        let ctx = ToolContext { workspace: case.path(), temp_dir: None, cancel: &cancel, writer: None };
        let command = if cfg!(windows) { "echo ready; Start-Sleep -Seconds 30" } else { "echo ready; sleep 30" };
        let mut live = String::new();
        let mut heard = |err: bool, text: String| {
            assert!(!err);
            live.push_str(&text);
            if live.contains("ready") {
                cancel.cancel()
            }
        };
        let out = StdShell.run(command, &ctx, Duration::from_secs(10), Some(&mut heard)).unwrap();
        assert!(out.stopped && !out.timed_out);
        assert_eq!(live, out.stdout);
        let mut kept = Kept::new(50, true);
        kept.take(&"好".as_bytes()[..2]);
        assert_eq!(kept.live(false), "");
        kept.take(&"好".as_bytes()[2..]);
        assert_eq!(kept.live(false), "好");
    }

    #[test]
    fn a_command_is_run_timed_and_stopped() {
        let case = crate::test_temp::case();
        let cancel = Cancel::new();
        let ctx = ToolContext { workspace: case.path(), temp_dir: None, cancel: &cancel, writer: None };
        let out = StdShell.run("echo shell-ok", &ctx, Duration::from_secs(30), None).unwrap();
        assert!(out.success() && out.stdout.contains("shell-ok"), "{out:?}");

        let failed = StdShell.run("exit 3", &ctx, Duration::from_secs(30), None).unwrap();
        assert_eq!((failed.exit_code, failed.success()), (Some(3), false));

        let sleep = if cfg!(windows) { "Start-Sleep -Seconds 30" } else { "sleep 30" };
        let slow = StdShell.run(sleep, &ctx, Duration::from_millis(300), None).unwrap();
        assert!(slow.timed_out && !slow.success() && slow.duration < Duration::from_secs(20), "{slow:?}");

        let stopper = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            stopper.cancel();
        });
        let stopped = StdShell.run(sleep, &ctx, Duration::from_secs(60), None).unwrap();
        assert!(stopped.stopped && stopped.duration < Duration::from_secs(20), "{stopped:?}");
    }

    #[test]
    fn temp_variables_are_local_to_each_shell_and_its_children() {
        let case = crate::test_temp::case();
        let scratch = case.path().join(".wnk").join("thread a");
        let ctx =
            ToolContext { workspace: case.path(), temp_dir: Some(&scratch), cancel: &Cancel::new(), writer: None };
        let inherited = || ["TEMP", "TMP", "TMPDIR"].map(std::env::var_os);
        let before = inherited();
        let command = if cfg!(windows) {
            r#"$env:TEMP; $env:TMP; $env:TMPDIR; [IO.File]::WriteAllText((Join-Path ([IO.Path]::GetTempPath()) 'part.txt'), 'ok')"#
        } else {
            r#"printf '%s\n' "$TEMP" "$TMP" "$TMPDIR"; printf ok > "$TMPDIR/part.txt""#
        };
        let out = StdShell.run(command, &ctx, Duration::from_secs(30), None).unwrap();
        assert!(out.success(), "{out:?}");
        assert_eq!(out.stdout.lines().collect::<Vec<_>>(), [scratch.to_str().unwrap(); 3]);
        assert_eq!(std::fs::read_to_string(scratch.join("part.txt")).unwrap(), "ok");
        assert_eq!(inherited(), before);
    }

    #[test]
    fn the_shell_tool_says_what_it_printed_and_how_it_ended() {
        let case = crate::test_temp::case();
        let here = case.path();
        let scratch = here.join(".wnk").join("one thread");
        let ctx = ToolContext { workspace: here, temp_dir: Some(&scratch), cancel: &Cancel::new(), writer: None };
        let tool = ShellTool(Arc::new(StdShell));
        let ran = tool.execute(&json!({"command": "echo tool-ok"}), &ctx);
        assert!(!ran.failed && ran.output.contains("tool-ok") && ran.output.contains("[exit code 0"), "{ran:?}");
        assert!(without_duration(&ran.output).ends_with("[exit code 0"), "{ran:?}");
        assert_eq!(without_duration("a · b\n[stopped]"), "a · b\n[stopped]");
        assert!(tool.execute(&json!({"command": "  "}), &ctx).failed);
        assert_eq!(tool.describe(&json!({"command": "cargo test\nmore"}), here).summary, "Shell: cargo test");
    }
}
