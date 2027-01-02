//! Diagnostics for approved file changes, from trusted stdio language servers.
//! Only an explicitly configured server can run. It starts with the first change it is
//! asked about and stays until the host lets go of [`Servers`], so a project is indexed
//! once. Each change opens its document, waits for the diagnostics and closes it again:
//! between changes the server reads every file from the disk, as a command that changes
//! one writes it.
use crate::{Cancel, util::cut};
use anyhow::{Context, ensure};
use async_lsp::{
    MainLoop, ServerSocket,
    lsp_types::{self as lsp, Url, notification as notify, request as req},
    router::Router,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, hash_map::Entry};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::{process::Stdio, sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex, mpsc};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

pub struct Servers {
    servers: Vec<Server>,
    /// The servers that run, each by its place in `servers` and its project. The lock is
    /// held for a whole check: one change is looked at at a time.
    sessions: Mutex<HashMap<(usize, PathBuf), Session>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    servers: Vec<Server>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Server {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    extensions: Vec<String>,
    language_id: String,
    /// How long one change waits: for the server to start, the first time, and for what it finds.
    #[serde(default = "default_timeout")]
    timeout_ms: u64,
}

fn default_timeout() -> u64 {
    30_000
}

impl Servers {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let Config { servers } = toml::from_str(&std::fs::read_to_string(path)?)?;
        for server in &servers {
            ensure!(
                !server.command.is_empty() && !server.language_id.is_empty() && !server.extensions.is_empty(),
                "Expected a command, language_id and extensions"
            );
            ensure!((1..=120_000).contains(&server.timeout_ms), "timeout_ms must be 1 to 120000");
        }
        Ok(Self { servers, sessions: Mutex::default() })
    }

    /// What the server for `path` says of `text`, which was just saved there. `None`: no server
    /// is for such a file, or it found nothing. Blocking: the servers run on the worker thread.
    pub(crate) fn check(
        self: &Arc<Self>,
        root: &Path,
        path: &Path,
        text: &str,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<String>> {
        let Some(ext) = path.extension().and_then(|s| s.to_str()) else { return Ok(None) };
        let Some(index) = self.servers.iter().position(|s| s.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext)))
        else {
            return Ok(None);
        };
        ensure!(text.len() <= 8 * 1024 * 1024, "File too large for diagnostics");
        let uri = Url::from_file_path(path).map_err(|_| anyhow::anyhow!("Invalid document URI"))?;
        let (servers, root, text, cancel) = (self.clone(), root.to_owned(), text.to_owned(), cancel.clone());
        let (done, result) = std::sync::mpsc::channel();
        crate::mcp::worker()?.spawn(async move {
            let _ = done.send(servers.diagnose(index, root, &uri, &text, &cancel).await);
        });
        result.recv().context("The language server check ended without a result")?
    }

    async fn diagnose(
        &self,
        index: usize,
        root: PathBuf,
        uri: &Url,
        text: &str,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<String>> {
        let server = &self.servers[index];
        let mut sessions = self.sessions.lock().await;
        let key = (index, root);
        let found = {
            let check = async {
                let session = match sessions.entry(key.clone()) {
                    Entry::Occupied(running) => running.into_mut(),
                    Entry::Vacant(free) => free.insert(Session::launch(server, &key.1).await?),
                };
                session.check(&server.language_id, uri, text).await
            };
            tokio::select! {
                _ = crate::mcp::stopped(cancel) => anyhow::bail!("LSP cancelled"),
                found = tokio::time::timeout(Duration::from_millis(server.timeout_ms), check) => found,
            }
        };
        // A server that only takes long stays, and goes on indexing for the next change. One
        // that failed is ended here, and the next change starts it again.
        let found = found.context("LSP diagnostics timed out")?;
        if found.is_err() {
            sessions.remove(&key);
        }
        found
    }
}

enum Update {
    Report(lsp::PublishDiagnosticsParams),
    Refresh,
    Indexing(bool),
}

/// How a server gives its diagnostics.
enum Diagnostics {
    /// It sends them when it has them.
    Pushed,
    /// It is asked, with the name it gave for what it offers.
    Pulled { identifier: Option<String> },
}

/// Told to the task that carries the messages of a server, to end it with the session.
struct Ended;

/// A language server that runs, and what was learned of it when it started.
struct Session {
    socket: ServerSocket,
    updates: mpsc::UnboundedReceiver<Update>,
    /// Killed when it is dropped. `None`: a test speaks to the server in memory.
    _child: Option<tokio::process::Child>,
    diagnostics: Diagnostics,
    /// Whether the server is told of a save, and then whether with the text.
    save: Option<bool>,
    indexing: bool,
    /// How many documents were opened. It is the version of the one that is open.
    opened: i32,
    /// A check that was given up left this document open.
    open: Option<Url>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // The task would else find that nobody speaks to it any more, which it takes for a fault.
        let _ = self.socket.emit(Ended);
    }
}

impl Session {
    async fn launch(server: &Server, root: &Path) -> anyhow::Result<Self> {
        let mut command = tokio::process::Command::new(&server.command);
        #[cfg(windows)]
        command.creation_flags(crate::util::CREATE_NO_WINDOW);
        let mut child = command
            .args(&server.args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("Cannot start language server")?;
        let read = child.stdout.take().context("No stdout")?;
        let write = child.stdin.take().context("No stdin")?;
        let root = Url::from_directory_path(root).map_err(|_| anyhow::anyhow!("Invalid workspace URI"))?;
        let mut session = Self::start(read, write, root).await?;
        session._child = Some(child);
        Ok(session)
    }

    async fn start(
        input: impl AsyncRead + Send + Unpin + 'static,
        output: impl AsyncWrite + Send + Unpin + 'static,
        root: Url,
    ) -> anyhow::Result<Self> {
        let folders = vec![lsp::WorkspaceFolder { uri: root.clone(), name: "workspace".into() }];
        let (tx, updates) = mpsc::unbounded_channel();
        let workspace = folders.clone();
        let (driver, socket) = MainLoop::new_client(move |_| {
            let mut router = Router::new(tx);
            router
                .notification::<notify::PublishDiagnostics>(|tx, params| {
                    let _ = tx.send(Update::Report(params));
                    ControlFlow::Continue(())
                })
                .request::<req::WorkspaceDiagnosticRefresh, _>(|tx, _| {
                    let _ = tx.send(Update::Refresh);
                    async { Ok(()) }
                })
                .request::<req::WorkspaceConfiguration, _>(|_, params| async move {
                    Ok(vec![Value::Null; params.items.len()])
                })
                .request::<req::WorkspaceFoldersRequest, _>(move |_, _| std::future::ready(Ok(Some(workspace.clone()))))
                .request::<req::WorkDoneProgressCreate, _>(|_, _| async { Ok(()) })
                .request::<req::RegisterCapability, _>(|_, _| async { Ok(()) })
                .event::<Ended>(|_, _| ControlFlow::Break(Ok(())))
                .unhandled_notification(|tx, n| {
                    if n.method == "experimental/serverStatus"
                        && let Some(ready) = n.params["quiescent"].as_bool()
                    {
                        let _ = tx.send(Update::Indexing(!ready));
                    }
                    ControlFlow::Continue(())
                });
            router
        });
        // It runs between the checks too: a server that nobody reads from stops indexing.
        tokio::spawn(async move {
            let _ = driver.run_buffered(input.compat(), output.compat_write()).await;
        });
        let params = serde_json::from_value(json!({
            "processId":std::process::id(),"rootUri":root,"workspaceFolders":folders,
            "capabilities":{"experimental":{"serverStatusNotification":true},
                "textDocument":{"publishDiagnostics":{"versionSupport":true},"diagnostic":{}},
                "workspace":{"configuration":true,"diagnostics":{"refreshSupport":true}}}
        }))?;
        let caps = socket.request::<req::Initialize>(params).await?.capabilities;
        socket.notify::<notify::Initialized>(lsp::InitializedParams {})?;
        let save = match caps.text_document_sync {
            Some(lsp::TextDocumentSyncCapability::Options(options)) => match options.save {
                None | Some(lsp::TextDocumentSyncSaveOptions::Supported(false)) => None,
                Some(lsp::TextDocumentSyncSaveOptions::Supported(true)) => Some(false),
                Some(lsp::TextDocumentSyncSaveOptions::SaveOptions(save)) => Some(save.include_text == Some(true)),
            },
            _ => None,
        };
        let diagnostics = match caps.diagnostic_provider {
            None => Diagnostics::Pushed,
            Some(lsp::DiagnosticServerCapabilities::Options(options)) => {
                Diagnostics::Pulled { identifier: options.identifier }
            }
            Some(lsp::DiagnosticServerCapabilities::RegistrationOptions(options)) => {
                Diagnostics::Pulled { identifier: options.diagnostic_options.identifier }
            }
        };
        Ok(Self { socket, updates, _child: None, diagnostics, save, indexing: false, opened: 0, open: None })
    }

    /// Open `uri` with `text`, take what the server says of it, and close it.
    async fn check(&mut self, language_id: &str, uri: &Url, text: &str) -> anyhow::Result<Option<String>> {
        self.close()?;
        // What came since the last check is of documents that are closed.
        while let Ok(update) = self.updates.try_recv() {
            if let Update::Indexing(active) = update {
                self.indexing = active;
            }
        }
        self.opened += 1;
        self.socket.notify::<notify::DidOpenTextDocument>(lsp::DidOpenTextDocumentParams {
            text_document: lsp::TextDocumentItem::new(uri.clone(), language_id.into(), self.opened, text.into()),
        })?;
        self.open = Some(uri.clone());
        if let Some(include_text) = self.save {
            self.socket.notify::<notify::DidSaveTextDocument>(lsp::DidSaveTextDocumentParams {
                text_document: lsp::TextDocumentIdentifier::new(uri.clone()),
                text: include_text.then(|| text.to_owned()),
            })?;
        }
        let found = self.collect(uri).await?;
        self.close()?;
        Ok(found)
    }

    fn close(&mut self) -> anyhow::Result<()> {
        if let Some(uri) = self.open.take() {
            self.socket.notify::<notify::DidCloseTextDocument>(lsp::DidCloseTextDocumentParams {
                text_document: lsp::TextDocumentIdentifier::new(uri),
            })?;
        }
        Ok(())
    }

    /// Some servers give an empty reply during startup, followed by a refresh
    /// when indexing completes. Keep listening until that point or the deadline.
    async fn collect(&mut self, uri: &Url) -> anyhow::Result<Option<String>> {
        let pulled = matches!(self.diagnostics, Diagnostics::Pulled { .. });
        let mut query = pulled;
        let mut empty = false;
        loop {
            if query
                && !self.indexing
                && let Diagnostics::Pulled { identifier } = &self.diagnostics
            {
                query = false;
                let params = lsp::DocumentDiagnosticParams {
                    text_document: lsp::TextDocumentIdentifier::new(uri.clone()),
                    identifier: identifier.clone(),
                    previous_result_id: None,
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                };
                let report = self.socket.request::<req::DocumentDiagnosticRequest>(params).await?;
                if let lsp::DocumentDiagnosticReportResult::Report(lsp::DocumentDiagnosticReport::Full(report)) = report
                {
                    if let Some(text) = format_items(&report.full_document_diagnostic_report.items) {
                        return Ok(Some(text));
                    }
                    empty = true;
                }
            }
            let update = if empty && !self.indexing {
                match tokio::time::timeout(Duration::from_millis(1500), self.updates.recv()).await {
                    Ok(update) => update,
                    Err(_) => return Ok(None),
                }
            } else {
                self.updates.recv().await
            };
            match update.context("Language server disconnected")? {
                Update::Refresh => query = pulled,
                Update::Indexing(active) => {
                    self.indexing = active;
                    query = !active && pulled;
                }
                Update::Report(params) if params.uri == *uri && params.version.is_none_or(|n| n == self.opened) => {
                    if let Some(text) = format_items(&params.diagnostics) {
                        return Ok(Some(text));
                    }
                    empty = true;
                }
                _ => {}
            }
        }
    }
}

fn format_items(items: &[lsp::Diagnostic]) -> Option<String> {
    let lines = items
        .iter()
        .filter_map(|d| {
            let severity = match d.severity {
                Some(lsp::DiagnosticSeverity::WARNING) => "warning",
                None | Some(lsp::DiagnosticSeverity::ERROR) => "error",
                _ => return None,
            };
            let pos = d.range.start;
            Some(format!(
                "{}:{} {severity} {}",
                pos.line.saturating_add(1),
                pos.character.saturating_add(1),
                cut(&d.message, 400)
            ))
        })
        .take(20)
        .collect::<Vec<_>>();
    (!lines.is_empty()).then(|| cut(&lines.join("\n"), 4000))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn one_server_answers_each_change_and_a_late_report_of_an_earlier_one_is_passed_over() {
        for pull in [false, true] {
            let uri = Url::parse("file:///project/main.rs").unwrap();
            let root = Url::parse("file:///project/").unwrap();
            let diagnostic = lsp::Diagnostic::new_simple(
                lsp::Range::new(lsp::Position::new(2, 4), lsp::Position::new(2, 5)),
                "wrong type".into(),
            );
            let started = Arc::new(AtomicUsize::new(0));
            let (initialized, closed) = (started.clone(), Arc::new(AtomicUsize::new(0)));
            let closes = closed.clone();
            let (server, _) = MainLoop::new_server(|client| {
                let mut router = Router::new((client, diagnostic));
                router
                    .request::<req::Initialize, _>(move |_, _| {
                        initialized.fetch_add(1, Ordering::SeqCst);
                        async move {
                            let mut result = lsp::InitializeResult::default();
                            if pull {
                                result.capabilities.diagnostic_provider =
                                    Some(lsp::DiagnosticServerCapabilities::Options(Default::default()))
                            }
                            Ok(result)
                        }
                    })
                    .notification::<notify::Initialized>(|_, _| ControlFlow::Continue(()))
                    .notification::<notify::DidOpenTextDocument>(move |(client, d), open| {
                        let (uri, now) = (open.text_document.uri, open.text_document.version);
                        assert_eq!(open.text_document.text, "let x");
                        if !pull {
                            // The report of the document before this one comes late, and says nothing is wrong.
                            for version in [now - 1, now] {
                                let items = if version == now { vec![d.clone()] } else { vec![] };
                                client
                                    .notify::<notify::PublishDiagnostics>(lsp::PublishDiagnosticsParams::new(
                                        uri.clone(),
                                        items,
                                        Some(version),
                                    ))
                                    .unwrap();
                            }
                        }
                        ControlFlow::Continue(())
                    })
                    .notification::<notify::DidCloseTextDocument>(move |_, _| {
                        closes.fetch_add(1, Ordering::SeqCst);
                        ControlFlow::Continue(())
                    })
                    .request::<req::DocumentDiagnosticRequest, _>(|(_, d), _| {
                        let items = vec![d.clone()];
                        async move {
                            Ok(lsp::DocumentDiagnosticReport::Full(lsp::RelatedFullDocumentDiagnosticReport {
                                related_documents: None,
                                full_document_diagnostic_report: lsp::FullDocumentDiagnosticReport {
                                    result_id: None,
                                    items,
                                },
                            })
                            .into())
                        }
                    });
                router
            });
            let (a, b) = tokio::io::duplex(16384);
            let (rx, tx) = tokio::io::split(a);
            let (r, w) = tokio::io::split(b);
            let server = tokio::spawn(server.run_buffered(rx.compat(), tx.compat_write()));
            let mut session = Session::start(r, w, root).await.unwrap();
            for change in 1..=2 {
                let answer =
                    tokio::time::timeout(Duration::from_secs(3), session.check("rust", &uri, "let x")).await.unwrap();
                assert_eq!(answer.unwrap().as_deref(), Some("3:5 error wrong type"));
                assert_eq!(session.opened, change);
            }
            // A check that was given up left its document open: the next one closes it first.
            session.open = Some(uri.clone());
            session.check("rust", &uri, "let x").await.unwrap();
            // The server read that close before the open it answered, after the closes of the two checks.
            assert!(closed.load(Ordering::SeqCst) >= 3);
            drop(session);
            let _ = server.await;
            assert_eq!(started.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    #[ignore = "Set WNK_TEST_RUST_ANALYZER to a local rust-analyzer executable"]
    fn real_rust_diagnostics() {
        let case = crate::test_temp::case();
        let dir = case.path();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname='demo'\nversion='0.1.0'\nedition='2021'\n").unwrap();
        let path = dir.join("src/main.rs");
        let text = "fn main() { let x = ; }";
        std::fs::write(&path, text).unwrap();
        let servers = Arc::new(Servers {
            servers: vec![Server {
                command: std::env::var("WNK_TEST_RUST_ANALYZER").unwrap(),
                args: vec![],
                language_id: "rust".into(),
                extensions: vec!["rs".into()],
                timeout_ms: 60000,
            }],
            sessions: Mutex::default(),
        });
        // The second change is answered by the server that the first one started.
        for _ in 0..2 {
            let diagnostics = servers.check(dir, &path, text, &Cancel::new()).unwrap().unwrap();
            assert!(diagnostics.contains("error"), "{diagnostics}");
        }
    }
}
