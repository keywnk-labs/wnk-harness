//! One worker owns a connection for one turn. Synchronous hosts need no Tokio runtime.
//! A failed discovery never exposes a partial catalog. Tool calls are never replayed.

use std::collections::HashSet;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use super::{Authorized, Error, Server, trust::Secrets};
use crate::{Cancel, tools::ToolOutcome, util::cut};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient,
    model::{
        CallToolRequestParams, ClientConfig, ContentBlock, Implementation, PaginatedRequestParams, ProtocolVersion,
    },
    service::RunningService,
};
use serde_json::Value;

type Service = RunningService<RoleClient, ClientConfig>;

/// An allowed tool, with its original server name.
pub struct Tool {
    pub name: String,
    pub description: String,
    pub schema: Value,
}

struct Call {
    name: String,
    args: serde_json::Map<String, Value>,
    cancel: Cancel,
    reply: mpsc::Sender<Result<ToolOutcome, Error>>,
}

/// Dropping the last owner closes the transport and joins its worker.
pub struct Connection {
    pub(super) name: String,
    version: String,
    tools: Vec<Tool>,
    send: Option<tokio::sync::mpsc::UnboundedSender<Call>>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.send.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Connection {
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn version(&self) -> &str {
        &self.version
    }
    pub fn tools(&self) -> &[Tool] {
        &self.tools
    }

    /// Low-level operation for a host that has already obtained tool approval.
    pub fn call(&self, tool: &str, args: &Value, cancel: &Cancel) -> Result<ToolOutcome, Error> {
        if cancel.is_cancelled() {
            return Err(Error::Stopped);
        }
        if !self.tools.iter().any(|t| t.name == tool) {
            return Err(Error::Forbidden);
        }
        let object = || Error::Format { what: "tool arguments", reason: "expected an object".into() };
        let args = args.as_object().ok_or_else(object)?.clone();
        let (reply, rx) = mpsc::channel();
        let call = Call { name: tool.into(), args, cancel: cancel.clone(), reply };
        self.send.as_ref().ok_or(Error::Closed)?.send(call).map_err(|_| Error::Closed)?;
        rx.recv().map_err(|_| Error::Call("the connection ended before an answer".into()))?
    }
}

async fn limited<T>(
    cancel: &Cancel,
    seconds: u64,
    operation: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    // The stop is told to this wait. It is not looked for again and again.
    let stopped = std::sync::Arc::new(tokio::sync::Notify::new());
    let tell = stopped.clone();
    cancel.on_cancel(move || tell.notify_one());
    tokio::select! {
        biased;
        () = stopped.notified() => Err(Error::Stopped),
        result = tokio::time::timeout(Duration::from_secs(seconds), operation) => result.map_err(|_| Error::Timeout)?,
    }
}

type Discovery = Result<(String, Vec<Tool>), Error>;

impl Authorized {
    /// Start the approved transport, negotiate a revision and list tools, without calling any of them.
    pub fn connect(self, cancel: &Cancel) -> Result<Connection, Error> {
        if cancel.is_cancelled() {
            return Err(Error::Stopped);
        }
        let name = self.name.clone();
        let cancel = cancel.clone();
        let (ready, wait) = mpsc::channel();
        let (send, incoming) = tokio::sync::mpsc::unbounded_channel();
        let start = |error: std::io::Error| Error::Start(error.to_string());
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(start)?;
        let worker = std::thread::Builder::new()
            .name(format!("mcp-{name}"))
            .spawn(move || {
                runtime.block_on(async move {
                    self.serve(&cancel, ready, incoming).await;
                    // On a cancelled startup, the transport schedules child cleanup as it drops.
                    tokio::task::yield_now().await;
                });
                runtime.shutdown_timeout(Duration::from_secs(1));
            })
            .map_err(start)?;
        match wait.recv().unwrap_or_else(|_| Err(Error::Start("the connection worker ended".into()))) {
            Ok((version, tools)) => Ok(Connection { name, version, tools, send: Some(send), worker: Some(worker) }),
            Err(error) => {
                let _ = worker.join();
                Err(error)
            }
        }
    }

    async fn negotiate(&self) -> Result<Service, Error> {
        let client =
            ClientConfig::new(Default::default(), Implementation::new("wnk-harness", env!("CARGO_PKG_VERSION")));
        let mode = ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: Some(ProtocolVersion::V_2025_11_25),
        };
        let service = match &self.program {
            Some(program) => {
                let pipes = super::stdio::spawn(program, &self.folder, &self.server.args, &self.variables)?;
                client.serve_with_lifecycle(pipes, mode).await
            }
            None => {
                let url = self.server.url.as_deref().ok_or_else(|| Error::Start("no command and no url".into()))?;
                let http = super::http::transport(url, &self.variables)?;
                client.serve_with_lifecycle(http, mode).await
            }
        };
        service.map_err(|error| match error {
            _ if error.is_authorization_required() => Error::Auth,
            rmcp::service::ClientInitializeError::NoCompatibleProtocolVersion { .. } => Error::Version,
            _ => Error::Handshake(super::reason(error, &self.secrets)),
        })
    }

    async fn serve(
        &self,
        cancel: &Cancel,
        ready: mpsc::Sender<Discovery>,
        mut incoming: tokio::sync::mpsc::UnboundedReceiver<Call>,
    ) {
        let mut active = None;
        let discover = async {
            let service = active.insert(self.negotiate().await?);
            let info =
                service.peer_info().ok_or_else(|| Error::Handshake("the server said nothing of itself".into()))?;
            if !ProtocolVersion::KNOWN_VERSIONS.contains(&info.protocol_version) {
                return Err(Error::Version);
            }
            let tools = if info.capabilities.tools.is_some() {
                catalog(service, &self.server, &self.secrets).await?
            } else {
                Vec::new()
            };
            Ok((info.protocol_version.to_string(), tools))
        };
        let result = limited(cancel, self.server.connect_timeout, discover).await;
        let available = result.is_ok();
        let listening = ready.send(result).is_ok();
        let Some(mut service) = active else { return };
        if available && listening {
            while let Some(call) = incoming.recv().await {
                let response = invoke(&service, call.name, call.args, &self.secrets);
                let result = limited(&call.cancel, self.server.call_timeout, response).await;
                let interrupted = matches!(result, Err(Error::Stopped | Error::Timeout));
                let _ = call.reply.send(result);
                if interrupted {
                    break;
                }
            }
        }
        let _ = service.close_with_timeout(Duration::from_secs(2)).await;
    }
}

async fn catalog(service: &Service, server: &Server, secrets: &Secrets) -> Result<Vec<Tool>, Error> {
    let mut cursor = None;
    let mut seen = HashSet::new();
    let mut names = HashSet::new();
    let mut tools = Vec::new();
    let mut size = 0;
    for _ in 0..100 {
        let params = cursor.map(|next| PaginatedRequestParams::default().with_cursor(Some(next)));
        let page = service.list_tools(params).await.map_err(|error| match error.is_authorization_required() {
            true => Error::Auth,
            false => Error::List(super::reason(error, secrets)),
        })?;
        for item in page.tools {
            let name = item.name.into_owned();
            if !server.permits(&name) {
                continue;
            }
            if name.is_empty()
                || name.len() > 256
                || name.contains(char::is_control)
                || secrets.clean(&name) != name
                || !names.insert(name.clone())
            {
                return Err(Error::List("a tool name is empty, repeated or not usable".into()));
            }
            let description = cut(&secrets.clean(item.description.as_deref().unwrap_or("")), 2000);
            let mut schema = Value::Object(std::sync::Arc::unwrap_or_clone(item.input_schema));
            secrets.scrub(&mut schema);
            size += name.len() + description.len() + schema.to_string().len();
            if size > 1024 * 1024 || tools.len() >= 512 {
                return Err(Error::Limit);
            }
            tools.push(Tool { name, description, schema });
        }
        let Some(next) = page.next_cursor else { return Ok(tools) };
        if next.len() > 8192 || !seen.insert(next.clone()) {
            return Err(Error::List("the list does not end".into()));
        }
        cursor = Some(next);
    }
    Err(Error::Limit)
}

async fn invoke(
    service: &Service,
    name: String,
    args: serde_json::Map<String, Value>,
    secrets: &Secrets,
) -> Result<ToolOutcome, Error> {
    let request = CallToolRequestParams::new(name).with_arguments(args);
    let result = service.call_tool(request).await.map_err(|error| match error.is_authorization_required() {
        true => Error::Auth,
        false => Error::Call(super::reason(error, secrets)),
    })?;
    let mut parts = Vec::new();
    for block in result.content {
        match block {
            ContentBlock::Text(text) => parts.push(text.text),
            _ => parts.push("[non-text MCP content omitted]".into()),
        }
    }
    if let Some(data) = result.structured_content {
        let json = data.to_string();
        if !parts.contains(&json) {
            parts.push(json)
        }
    }
    let output = cut(&secrets.clean(&parts.join("\n")), 12000);
    Ok(ToolOutcome { output, failed: result.is_error.unwrap_or(false) })
}
