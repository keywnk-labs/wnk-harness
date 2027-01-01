//! One worker thread serves every connection of the process. Synchronous hosts need no Tokio runtime.
//! A failed discovery never exposes a partial catalog. Tool calls are never replayed.

use std::collections::HashSet;
use std::convert::Infallible;
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

use super::{
    Authorized, Error, Server,
    handler::Handler,
    operations::{Image, Operation},
    skills::Manifests,
    trust::Secrets,
};
use crate::{
    Cancel,
    tools::{OUTPUT_CHAR_CAP, ToolOutcome, truncate_head_tail},
    util::{cut, lock},
};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient,
    model::{ContentBlock, PaginatedRequestParams, ProtocolVersion},
    service::RunningService,
};
use serde_json::Value;
use tokio::sync::{Notify, Semaphore, mpsc::unbounded_channel, watch};

pub(super) type Service = RunningService<RoleClient, Arc<Handler>>;

/// An allowed tool, with its original server name.
pub struct Tool {
    pub name: String,
    pub description: String,
    pub schema: Value,
    /// The method of the protocol that it stands for. None for a tool of the server itself.
    pub(super) operation: Option<Operation>,
}

type Output = (ToolOutcome, Option<Vec<u8>>);
pub(super) enum Notice {
    Finished(Result<Output, Error>),
    Update(crate::tools::ToolEvent),
    Input(crate::tools::ToolEvent, tokio::sync::oneshot::Sender<Option<String>>),
}

enum Request {
    Invoke(Call),
    Refresh(Cancel, mpsc::Sender<Discovery>),
}

struct Call {
    name: String,
    operation: Option<Operation>,
    args: serde_json::Map<String, Value>,
    cancel: Cancel,
    reply: mpsc::Sender<Notice>,
}

/// An immutable catalog on a live connection. Closing any snapshot, or dropping the
/// last one, ends the server program and waits for it to stop.
pub struct Connection {
    link: Arc<Link>,
    version: String,
    tools: Vec<Tool>,
}

struct Link {
    plan: Arc<Authorized>,
    calls: tokio::sync::mpsc::UnboundedSender<Request>,
    closing: watch::Sender<bool>,
    // Disconnected when its task is over: the transport is closed by then.
    ended: Mutex<mpsc::Receiver<Infallible>>,
}

impl Drop for Link {
    fn drop(&mut self) {
        let _ = self.closing.send(true);
        let _ = lock(&self.ended).recv();
    }
}

impl Connection {
    pub fn name(&self) -> &str {
        &self.link.plan.name
    }
    pub fn version(&self) -> &str {
        &self.version
    }
    pub fn tools(&self) -> &[Tool] {
        &self.tools
    }

    /// Recheck the catalog at a turn boundary. SDK cache entries are scoped to this
    /// connection. Tools already handed to a turn retain their original schema and aliases.
    /// A recheck that fails or is stopped ends nothing: while [Self::is_open], this snapshot
    /// still takes calls.
    pub fn refreshed(&self, cancel: &Cancel) -> Result<Self, Error> {
        self.refresh(cancel)?.wait()
    }

    fn refresh(&self, cancel: &Cancel) -> Result<Starting, Error> {
        let (reply, ready) = mpsc::channel();
        self.link.calls.send(Request::Refresh(cancel.clone(), reply)).map_err(|_| Error::Closed)?;
        Ok(Starting { link: self.link.clone(), ready })
    }

    /// Low-level operation for a host that has already obtained tool approval. A question of
    /// the server is declined, and a picture in the result is left out.
    pub fn call(&self, tool: &str, args: &Value, cancel: &Cancel) -> Result<ToolOutcome, Error> {
        self.call_with(tool, args, cancel, &mut |_| None).map(|(outcome, _)| outcome)
    }

    /// Like [Self::call], with a host that hears what happens while the server works and
    /// answers what it asks. The first supported image of the result is beside its text.
    pub fn call_with(
        &self,
        tool: &str,
        args: &Value,
        cancel: &Cancel,
        host: &mut dyn FnMut(crate::tools::ToolEvent) -> Option<String>,
    ) -> Result<Output, Error> {
        let Some(found) = self.tools.iter().find(|t| t.name == tool) else { return Err(Error::Forbidden) };
        let object = || Error::Format { what: "tool arguments", reason: "expected an object".into() };
        let args = args.as_object().ok_or_else(object)?.clone();
        let (reply, rx) = mpsc::channel();
        let call = Call { name: tool.into(), operation: found.operation, args, cancel: cancel.clone(), reply };
        self.link.calls.send(Request::Invoke(call)).map_err(|_| Error::Closed)?;
        loop {
            match rx.recv().map_err(|_| Error::Call("the connection ended before an answer".into()))? {
                Notice::Finished(result) => return result,
                Notice::Update(event) => {
                    host(event);
                }
                Notice::Input(event, reply) => {
                    let _ = reply.send(host(event));
                }
            }
        }
    }

    /// End it, and wait until its program is gone. A call that is under way fails as stopped.
    pub fn close(&self) {
        let _ = self.link.closing.send(true);
        let _ = lock(&self.link.ended).recv();
    }

    /// Whether it still takes a call. One that was stopped or took too long ended it, and so
    /// did a server that went away.
    pub fn is_open(&self) -> bool {
        !self.link.calls.is_closed()
    }

    /// Whether it was made from this plan: the same settings, program, folder and credentials.
    /// A host that keeps a connection for the next turn asks this before it uses it again.
    pub fn serves(&self, plan: &Authorized) -> bool {
        *self.link.plan == *plan
    }
}

/// End these together, and wait until the program of each is gone.
pub fn close(connections: &[Arc<Connection>]) {
    for connection in connections {
        let _ = connection.link.closing.send(true);
    }
    connections.iter().for_each(|connection| connection.close());
}

/// The thread that drives every connection. It starts with the first of them and lasts as long
/// as the process: a host connects again for each conversation, and a thread for each server
/// would be one more to start and to end every time.
pub(super) fn worker() -> Result<&'static tokio::runtime::Handle, Error> {
    static WORKER: OnceLock<Result<tokio::runtime::Handle, String>> = OnceLock::new();
    let started = WORKER.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
        let handle = runtime.handle().clone();
        let forever = move || runtime.block_on(std::future::pending::<()>());
        std::thread::Builder::new().name("mcp".into()).spawn(forever).map_err(|e| e.to_string())?;
        Ok(handle)
    });
    started.as_ref().map_err(|why| Error::Start(why.clone()))
}

/// Programs that start all at once slow each other past the time each has to start.
static STARTING: Semaphore = Semaphore::const_new(8);

/// Over when `cancel` is. The stop is told to this wait, which does not look for it again and again.
pub(super) async fn stopped(cancel: &Cancel) {
    let told = Arc::new(Notify::new());
    let tell = told.clone();
    cancel.on_cancel(move || tell.notify_one());
    told.notified().await
}

type Discovery = Result<(String, Vec<Tool>), Error>;

/// A connection that is being made on the worker.
struct Starting {
    link: Arc<Link>,
    ready: mpsc::Receiver<Discovery>,
}

impl Starting {
    fn wait(self) -> Result<Connection, Error> {
        let (version, tools) = self.ready.recv().map_err(|_| Error::Closed)??;
        Ok(Connection { link: self.link, version, tools })
    }
}

/// Connect these servers together. Each starts its transport, negotiates a revision and lists
/// its tools, without calling any of them. The results are in the order of the plans.
pub fn connect(plans: Vec<Authorized>, cancel: &Cancel) -> Vec<Result<Connection, Error>> {
    prepare(plans.into_iter().map(|plan| (plan, None)), cancel)
}

/// [connect], for a host that keeps its connections from turn to turn. A plan comes with the
/// connection that the host has for it, if any. One that is open and still serves the plan
/// lists its tools anew and keeps its program ([Connection::refreshed]). Any other plan is
/// connected. All of them are asked before any is waited for.
pub fn prepare(
    plans: impl IntoIterator<Item = (Authorized, Option<Arc<Connection>>)>,
    cancel: &Cancel,
) -> Vec<Result<Connection, Error>> {
    let starting: Vec<_> = plans
        .into_iter()
        .map(|(plan, live)| match live {
            Some(connection) if connection.is_open() && connection.serves(&plan) => connection.refresh(cancel),
            _ => plan.start(cancel),
        })
        .collect();
    starting.into_iter().map(|starting| starting?.wait()).collect()
}

impl Authorized {
    /// [connect] for one server.
    pub fn connect(self, cancel: &Cancel) -> Result<Connection, Error> {
        self.start(cancel)?.wait()
    }

    fn start(self, cancel: &Cancel) -> Result<Starting, Error> {
        let plan = Arc::new(self);
        let (tell, ready) = mpsc::channel();
        let (calls, incoming) = unbounded_channel();
        let (closing, closed) = watch::channel(false);
        let (alive, ended) = mpsc::channel();
        worker()?.spawn(serve(plan.clone(), cancel.clone(), tell, incoming, closed, alive));
        let link = Arc::new(Link { plan, calls, closing, ended: Mutex::new(ended) });
        Ok(Starting { link, ready })
    }

    async fn negotiate(self: &Arc<Self>) -> Result<Service, Error> {
        let client = Arc::new(Handler::new(self.clone()));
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
}

/// One connection, from its start to its end. `_alive` is dropped with it, which is how its end is seen.
async fn serve(
    plan: Arc<Authorized>,
    cancel: Cancel,
    ready: mpsc::Sender<Discovery>,
    mut calls: tokio::sync::mpsc::UnboundedReceiver<Request>,
    mut closing: watch::Receiver<bool>,
    _alive: mpsc::Sender<Infallible>,
) {
    let mut changes = Changes::default();
    let mut active = None;
    let discover = async {
        // The time to connect begins when its turn to start comes.
        let _turn = STARTING.acquire().await;
        let found = async {
            let service = active.insert(plan.negotiate().await?);
            let config = service.response_cache_config().await.with_serve_stale_on_error(false);
            service.set_response_cache_config(config).await;
            discover_tools(service, &plan, &mut changes).await
        };
        tokio::time::timeout(Duration::from_secs(plan.server.connect_timeout), found)
            .await
            .map_err(|_| Error::Timeout)?
    };
    let result = tokio::select! {
        biased;
        () = stopped(&cancel) => Err(Error::Stopped),
        result = discover => result,
    };
    let available = result.is_ok();
    let listening = ready.send(result).is_ok();
    if let Some(mut service) = active {
        // Nobody calls a server that gave no catalog, or whose catalog nobody waited for.
        let mut open = available && listening;
        let mut manifests = Manifests::new();
        while open {
            let call = tokio::select! {
                biased;
                _ = closing.changed() => break,
                call = calls.recv() => match call {
                    Some(call) => call,
                    None => break,
                },
            };
            let call = match call {
                Request::Invoke(call) => call,
                Request::Refresh(cancel, reply) => {
                    let result = tokio::select! {
                        biased;
                        _ = closing.changed() => {
                            let _ = reply.send(Err(Error::Stopped));
                            break;
                        }
                        _ = stopped(&cancel) => Err(Error::Stopped),
                        result = tokio::time::timeout(
                            Duration::from_secs(plan.server.connect_timeout),
                            discover_tools(&service, &plan, &mut changes)
                        ) => result.unwrap_or(Err(Error::Timeout)),
                    };
                    // A list can be asked for again, and nothing was changed by asking. One that
                    // failed, came late or was stopped leaves the connection and what its program holds.
                    open = !service.is_transport_closed();
                    if !open {
                        calls.close();
                    }
                    let _ = reply.send(result);
                    continue;
                }
            };
            service.service().begin(call.reply.clone());
            let mut task = None;
            let response =
                invoke(&service, call.name, call.operation, call.args, &plan.secrets, &mut task, &mut manifests);
            let result = tokio::select! {
                biased;
                _ = closing.changed() => Err(Error::Stopped),
                _ = stopped(&call.cancel) => Err(Error::Stopped),
                result = service.service().timed(plan.server.call_timeout,response) => result,
            };
            if matches!(result, Err(Error::Stopped | Error::Timeout))
                && let Some(id) = task
            {
                super::tasks::cancel_pending(&service, id).await;
            }
            // A server that did not answer in time, or was stopped, is not asked again.
            open = !matches!(result, Err(Error::Stopped | Error::Timeout)) && !service.is_transport_closed();
            if !open {
                // Before the answer: who gets it can then see that the connection is over.
                calls.close();
            }
            service.service().end();
            let _ = call.reply.send(Notice::Finished(result));
        }
        // A call that came since was never sent, and is told so.
        calls.close();
        while let Ok(call) = calls.try_recv() {
            match call {
                Request::Invoke(call) => {
                    let _ = call.reply.send(Notice::Finished(Err(Error::Closed)));
                }
                Request::Refresh(_, reply) => {
                    let _ = reply.send(Err(Error::Closed));
                }
            }
        }
        changes.stream.shutdown().await;
        // How long a server at an address has to end its session. A program has less: see `Pipes::close`.
        let _ = service.close_with_timeout(Duration::from_secs(2)).await;
    }
    // A transport that is dropped ends its program in a task of its own. Let that begin before
    // this connection counts as over.
    tokio::task::yield_now().await;
}

/// The most that a server has to take a subscription.
const SUBSCRIBE_WAIT: Duration = Duration::from_secs(2);

/// How a connection hears that its lists changed.
#[derive(Default)]
struct Changes {
    /// The subscription, while the server keeps it. One that ended is asked for again.
    stream: tokio::task::JoinSet<()>,
    /// The server said that it tells of changes, and did not take the subscription.
    refused: bool,
}

// The SDK invalidates the appropriate cached pages before routing each notification.
// Modern peers deliver these through a subscription. Legacy peers send them directly.
async fn listen(service: &Service, plan: &Authorized, changes: &mut Changes) {
    use rmcp::model::SubscriptionFilter;
    let Some(info) = service.peer_info() else { return };
    if changes.refused || info.protocol_version != ProtocolVersion::V_2026_07_28 {
        return;
    }
    while changes.stream.try_join_next().is_some() {}
    if !changes.stream.is_empty() {
        return;
    }
    let caps = &info.capabilities;
    let mut filter = SubscriptionFilter::new();
    filter.tools_list_changed = caps.tools.as_ref().and_then(|t| t.list_changed).filter(|v| *v);
    filter.prompts_list_changed = caps.prompts.as_ref().and_then(|t| t.list_changed).filter(|v| *v);
    filter.resources_list_changed = caps.resources.as_ref().and_then(|t| t.list_changed).filter(|v| *v);
    if filter == SubscriptionFilter::default() {
        return;
    }
    // The wait is part of the time to connect, so it takes a quarter of that at most.
    let wait = (Duration::from_secs(plan.server.connect_timeout) / 4).min(SUBSCRIBE_WAIT);
    match tokio::time::timeout(wait, service.listen(filter)).await {
        Ok(Ok(mut stream)) => {
            let peer = service.peer().clone();
            changes.stream.spawn(async move {
                while let Ok(Some(_)) = stream.next().await {}
                // The server may have changed while the stream was down.
                peer.clear_response_cache().await;
            });
        }
        // A subscription is optional, and the lists are still read again when their time is
        // over. A server that did not take it is not made to keep every turn waiting for it.
        _ => changes.refused = true,
    }
}

async fn discover_tools(service: &Service, plan: &Authorized, changes: &mut Changes) -> Discovery {
    listen(service, plan, changes).await;
    let info = service.peer_info().ok_or_else(|| Error::Handshake("the server said nothing of itself".into()))?;
    if !ProtocolVersion::KNOWN_VERSIONS.contains(&info.protocol_version) {
        return Err(Error::Version);
    }
    let mut tools = if info.capabilities.tools.is_some() {
        catalog(service, &plan.server, &plan.secrets).await?
    } else {
        Vec::new()
    };
    super::operations::add(&mut tools, &info.capabilities, &plan.server);
    Ok((info.protocol_version.to_string(), tools))
}

/// The most that the tools of one server may take together. More fits no conversation:
/// `allowed_tools` names the ones that are wanted.
const CATALOG_BYTES: usize = 1024 * 1024;

/// Every page of the list. The time to connect ends a list that goes on.
async fn catalog(service: &Service, server: &Server, secrets: &Secrets) -> Result<Vec<Tool>, Error> {
    let mut cursor = None;
    let mut seen = HashSet::new();
    let mut names = HashSet::new();
    let mut tools = Vec::new();
    let mut size = 0;
    loop {
        let params = cursor.map(|next| PaginatedRequestParams::default().with_cursor(Some(next)));
        let page = service.list_tools(params).await.map_err(|error| match error.is_authorization_required() {
            true => Error::Auth,
            false => Error::List(super::reason(error, secrets)),
        })?;
        for item in page.tools {
            let name = item.name.into_owned();
            // A tool is called by its name as the server gave it. One whose name cannot be shown,
            // or names no single tool, is left out, and the others stay.
            if !server.permits(&name)
                || name.is_empty()
                || name.contains(char::is_control)
                || secrets.clean(&name) != name
                || !names.insert(name.clone())
            {
                continue;
            }
            let description = cut(&secrets.clean(item.description.as_deref().unwrap_or("")), 2000);
            let mut schema = Value::Object(std::sync::Arc::unwrap_or_clone(item.input_schema));
            secrets.scrub(&mut schema);
            size += name.len() + description.len() + schema.to_string().len();
            if size > CATALOG_BYTES {
                return Err(Error::Limit);
            }
            tools.push(Tool { name, description, schema, operation: None });
        }
        let Some(next) = page.next_cursor else { return Ok(tools) };
        if !seen.insert(next.clone()) {
            return Err(Error::List("the list comes back to a page it gave before".into()));
        }
        cursor = Some(next);
    }
}

async fn invoke(
    service: &Service,
    name: String,
    operation: Option<Operation>,
    args: serde_json::Map<String, Value>,
    secrets: &Secrets,
    active_task: &mut Option<String>,
    manifests: &mut Manifests,
) -> Result<Output, Error> {
    let mut image = Image::default();
    let outcome = match operation {
        Some(operation) => {
            super::operations::run(service, operation, &args, secrets, &mut image, active_task, manifests).await?
        }
        None => render(super::tasks::call(service, name, args, secrets, active_task).await?, secrets, &mut image),
    };
    Ok((outcome, image.0))
}

/// The result of a tool as text. Its first picture is kept beside it.
pub(super) fn render(result: rmcp::model::CallToolResult, secrets: &Secrets, image: &mut Image) -> ToolOutcome {
    let mut parts = Vec::new();
    for block in result.content {
        match block {
            ContentBlock::Text(text) => parts.push(text.text),
            ContentBlock::Image(block) => parts.push(image.take_block(&block.mime_type, &block.data).into()),
            _ => parts.push("[non-text MCP content omitted]".into()),
        }
    }
    if let Some(data) = result.structured_content {
        let json = data.to_string();
        if !parts.contains(&json) {
            parts.push(json)
        }
    }
    // As much as a command may say, and its end as well as its beginning: that is where a result or a failure is.
    let output = truncate_head_tail(&secrets.clean(&parts.join("\n")), OUTPUT_CHAR_CAP);
    ToolOutcome { output, failed: result.is_error.unwrap_or(false) }
}
