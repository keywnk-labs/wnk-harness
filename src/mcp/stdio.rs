//! A connector has its own protocol pipes and no access to the CLI's input or model environment.

use super::{Error, trust::Variables};
use rmcp::{
    RoleClient,
    service::{RxJsonRpcMessage, TxJsonRpcMessage},
    transport::{TokioChildProcess, Transport},
};
use std::{path::Path, process::Stdio};

pub(super) fn spawn(program: &Path, folder: &Path, args: &[String], env: &Variables) -> Result<Pipes, Error> {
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
        // How this computer reaches the network: a server that is fetched or calls out needs it.
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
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
        .map(|(transport, _)| Pipes(transport))
        .map_err(|error| Error::Start(error.to_string()))
}

pub(super) struct Pipes(TokioChildProcess);

impl Transport<RoleClient> for Pipes {
    type Error = std::io::Error;
    fn send(
        &mut self,
        request: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = std::io::Result<()>> + Send + 'static {
        self.0.send(request)
    }
    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        self.0.receive().await
    }
    async fn close(&mut self) -> std::io::Result<()> {
        // Keep the runtime alive for the SDK's process-tree kill if the server ignores EOF.
        tokio::time::timeout(std::time::Duration::from_millis(500), self.0.graceful_shutdown()).await.unwrap_or(Ok(()))
    }
}
