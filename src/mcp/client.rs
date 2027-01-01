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
        let args = args.as_object().ok_or(Error::Format("tool arguments"))?.clone();
        let (reply, rx) = mpsc::channel();
        let call = Call { name: tool.into(), args, cancel: cancel.clone(), reply };
        self.send.as_ref().ok_or(Error::Call)?.send(call).map_err(|_| Error::Call)?;
        rx.recv().map_err(|_| Error::Call)?
    }
}

async fn limited<T>(
    cancel: &Cancel,
    seconds: u64,
    operation: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    let cancelled = async {
        while !cancel.is_cancelled() {
            tokio::time::sleep(Duration::from_millis(35)).await;
        }
    };
    tokio::select! {
        biased;
        ()=cancelled=>Err(Error::Stopped),
        result=tokio::time::timeout(Duration::from_secs(seconds),operation)=> result.map_err(|_|Error::Timeout)?,
    }
}

impl Authorized<'_> {
    /// Start the approved transport, negotiate a revision and list tools, without calling any of them.
    pub fn connect(self, cancel: &Cancel) -> Result<Connection, Error> {
        if cancel.is_cancelled() {
            return Err(Error::Stopped);
        }
        let Self { name, server, local, variables, secrets } = self;
        let server = server.clone();
        let cancel = cancel.clone();
        let (ready, wait) = mpsc::channel();
        let (send, mut incoming) = tokio::sync::mpsc::unbounded_channel::<Call>();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|_| Error::Start)?;
        let worker = std::thread::Builder::new()
            .name(format!("mcp-{name}"))
            .spawn(move || {
                runtime.block_on(async move {
                    let open = async {
                        let client = ClientConfig::new(
                            Default::default(),
                            Implementation::new("wnk-harness", env!("CARGO_PKG_VERSION")),
                        );
                        let mode = ClientLifecycleMode::Auto {
                            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
                            legacy_version: Some(ProtocolVersion::V_2025_11_25),
                        };
                        let service = match local {
                            Some((program, folder)) => {
                                let pipes = super::stdio::spawn(&program, &folder, &server.args, &variables)?;
                                client.serve_with_lifecycle(pipes, mode).await
                            }
                            None => {
                                let http =
                                    super::http::transport(server.url.as_deref().ok_or(Error::Start)?, &variables)?;
                                client.serve_with_lifecycle(http, mode).await
                            }
                        }
                        .map_err(|_| Error::Handshake)?;
                        let info = service.peer_info().ok_or(Error::Handshake)?;
                        if !ProtocolVersion::KNOWN_VERSIONS.contains(&info.protocol_version) {
                            return Err(Error::Handshake);
                        }
                        let tools = if info.capabilities.tools.is_some() {
                            catalog(&service, &server, &secrets).await?
                        } else {
                            Vec::new()
                        };
                        let version = info.protocol_version.to_string();
                        Ok((service, version, tools))
                    };
                    match limited(&cancel, server.connect_timeout, open).await {
                        Err(error) => {
                            let _ = ready.send(Err(error));
                        }
                        Ok((mut service, version, tools)) => {
                            if ready.send(Ok((version, tools))).is_ok() {
                                while let Some(call) = incoming.recv().await {
                                    let response = invoke(&service, call.name, call.args, &secrets);
                                    let result = limited(&call.cancel, server.call_timeout, response).await;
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
                    // Give the SDK's child-on-drop cleanup a chance to run after a cancelled startup.
                    tokio::task::yield_now().await;
                });
                runtime.shutdown_timeout(Duration::from_secs(1));
            })
            .map_err(|_| Error::Start)?;
        match wait.recv().unwrap_or(Err(Error::Start)) {
            Ok((version, tools)) => {
                Ok(Connection { name: name.into(), version, tools, send: Some(send), worker: Some(worker) })
            }
            Err(error) => {
                let _ = worker.join();
                Err(error)
            }
        }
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
        let page = service.list_tools(params).await.map_err(|_| Error::List)?;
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
                return Err(Error::List);
            }
            let description = cut(&secrets.clean(item.description.as_deref().unwrap_or("")), 2000);
            let schema = Value::Object(std::sync::Arc::unwrap_or_clone(item.input_schema));
            let json = schema.to_string();
            size += name.len() + description.len() + json.len();
            if size > 1024 * 1024 || tools.len() >= 512 {
                return Err(Error::Limit);
            }
            if secrets.clean(&json) != json {
                return Err(Error::List);
            }
            tools.push(Tool { name, description, schema });
        }
        let Some(next) = page.next_cursor else { return Ok(tools) };
        if next.len() > 8192 || !seen.insert(next.clone()) {
            return Err(Error::List);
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
    let result = service.call_tool(request).await.map_err(|_| Error::Call)?;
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
