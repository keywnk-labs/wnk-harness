//! Opt-in command containment. Never fall back to an unrestricted shell.
use super::{Output, ShellOutput, ShellRunner, ToolContext};
use std::time::Duration;

/// Windows Job Object or Linux bubblewrap. This affects the shell tool only.
pub struct SandboxShell;

impl ShellRunner for SandboxShell {
    fn run(&self, command: &str, ctx: &ToolContext<'_>, timeout: Duration) -> anyhow::Result<ShellOutput> {
        self.stream(command, ctx, timeout, &mut |_, _| {})
    }
    fn stream(
        &self,
        command: &str,
        ctx: &ToolContext<'_>,
        timeout: Duration,
        output: &mut Output<'_>,
    ) -> anyhow::Result<ShellOutput> {
        sandbox(command, ctx, timeout, output)
    }
}

#[cfg(windows)]
fn sandbox(
    command: &str,
    ctx: &ToolContext<'_>,
    timeout: Duration,
    output: &mut Output<'_>,
) -> anyhow::Result<ShellOutput> {
    use std::os::windows::process::CommandExt;
    let root = std::env::var_os("SystemRoot").ok_or_else(|| anyhow::anyhow!("Missing SystemRoot"))?;
    let mut shell = std::process::Command::new(
        std::path::PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe"),
    );
    shell.creation_flags(super::CREATE_NO_WINDOW).args(["-NoProfile","-NonInteractive","-Command",
        "[Console]::InputEncoding=[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); $script=[Console]::In.ReadToEnd(); & ([scriptblock]::Create($script)); if (!$?) {exit 1}"]);
    super::run_process(shell, ctx, timeout, output, Some(command.as_bytes().to_vec()), true)
}

#[cfg(windows)]
pub(super) fn attach(child: &std::process::Child) -> std::io::Result<std::os::windows::io::OwnedHandle> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::System::JobObjects::*;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
    limits.BasicLimitInformation.ActiveProcessLimit = 64;
    // SAFETY: no name or inheritable handle. Transfer the one successful
    // CreateJobObjectW handle to OwnedHandle and borrow both handles only
    // for the duration of the two synchronous calls.
    unsafe {
        let raw = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if raw.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let handle = OwnedHandle::from_raw_handle(raw);
        if SetInformationJobObject(
            raw,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        ) == 0
            || AssignProcessToJobObject(raw, child.as_raw_handle()) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        Ok(handle)
    }
}

#[cfg(target_os = "linux")]
fn sandbox(
    command: &str,
    ctx: &ToolContext<'_>,
    timeout: Duration,
    output: &mut Output<'_>,
) -> anyhow::Result<ShellOutput> {
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    let root = ctx.workspace.canonicalize()?;
    anyhow::ensure!(root != Path::new("/"), "Select a project directory");
    let mut cmd = std::process::Command::new("bwrap");
    cmd.process_group(0).args([
        "--die-with-parent",
        "--unshare-all",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--clearenv",
        "--setenv",
        "PATH",
        "/usr/bin:/bin",
        "--setenv",
        "HOME",
        "/tmp",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
    ]);
    for dir in ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc/ld.so.cache"] {
        if Path::new(dir).exists() {
            cmd.args(["--ro-bind", dir, dir]);
        }
    }
    if let Some(scratch) = ctx.temp_dir {
        cmd.arg("--bind").arg(scratch).arg("/tmp/work");
        for name in ["TEMP", "TMP", "TMPDIR"] {
            cmd.args(["--setenv", name, "/tmp/work"]);
        }
    }
    cmd.arg("--bind").arg(root).args(["/work", "--chdir", "/work", "--", "/bin/sh", "-c", command]);
    super::run_command(cmd, ctx, timeout, output)
}

#[cfg(not(any(target_os = "linux", windows)))]
fn sandbox(_: &str, _: &ToolContext<'_>, _: Duration, _: &mut Output<'_>) -> anyhow::Result<ShellOutput> {
    anyhow::bail!("No sandbox available on this platform")
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    #[test]
    fn job_shell_receives_utf8_only_after_assignment() {
        let dir = crate::test_temp::case();
        let ctx = ToolContext { workspace: dir.path(), temp_dir: None, cancel: &crate::Cancel::new(), writer: None };
        let out = SandboxShell.run("Write-Output 'job 好'; exit 7", &ctx, Duration::from_secs(15)).unwrap();
        assert_eq!(out.stdout.trim(), "job 好", "{out:?}");
        assert_eq!(out.exit_code, Some(7));
    }
}
