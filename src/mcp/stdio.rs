//! A connector has its own protocol pipes and no access to the CLI's input or model environment.

use super::{Error, trust::Variables};
use rmcp::transport::TokioChildProcess;
use std::{path::Path, process::Stdio};

pub(super) fn spawn(
    program: &Path,
    folder: &Path,
    args: &[String],
    env: &Variables,
) -> Result<TokioChildProcess, Error> {
    let mut command = tokio::process::Command::new(program);
    command.current_dir(folder).args(args).env_clear().kill_on_drop(true);
    for key in [
        "PATH",
        "HOME",
        "USER",
        "USERPROFILE",
        "SystemRoot",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
        "TMPDIR",
        "LANG",
        "LC_ALL",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command.envs(env);
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    // The SDK owns the job object (Windows) or process group (Unix), including any grandchildren.
    TokioChildProcess::builder(command)
        .stderr(Stdio::null())
        .max_line_length(super::MESSAGE_BYTES)
        .process_tree_cleanup(true)
        .spawn()
        .map(|(transport, _)| transport)
        .map_err(|_| Error::Start)
}
