//! One bounded stdio diagnostics session per approved file change.
//! Only an explicitly configured, trusted language server can run.
use crate::{Cancel, util::cut};
use anyhow::{Context, bail, ensure};
use async_lsp::{
    MainLoop, ServerSocket,
    lsp_types::{self as lsp, Url, notification as notify, request as req},
    router::Router,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::ops::ControlFlow;
use std::{path::Path, process::Stdio, time::Duration};
use tokio::sync::mpsc;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Servers {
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
    timeout_ms: Option<u64>,
}

impl Servers {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let servers: Self = toml::from_str(&std::fs::read_to_string(path)?)?;
        for server in &servers.servers {
            ensure!(
                !server.command.is_empty() && !server.language_id.is_empty() && !server.extensions.is_empty(),
                "Expected a command, language_id and extensions"
            );
            ensure!((1..=120000).contains(&server.timeout_ms.unwrap_or(30000)), "timeout_ms must be 1 to 120000");
        }
        Ok(servers)
    }

    pub(crate) fn check(
        &self,
        root: &Path,
        path: &Path,
        text: &str,
        cancel: &Cancel,
    ) -> anyhow::Result<Option<String>> {
        let Some(ext) = path.extension().and_then(|s| s.to_str()) else { return Ok(None) };
        let Some(server) = self.servers.iter().find(|s| s.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext)))
        else {
            return Ok(None);
        };
        ensure!(path.starts_with(root) && !cancel.is_cancelled(), "LSP request stopped");
        ensure!(text.len() <= 8 * 1024 * 1024, "File too large for diagnostics");
        let root_uri = Url::from_directory_path(root).map_err(|_| anyhow::anyhow!("Invalid workspace URI"))?;
        let uri = Url::from_file_path(path).map_err(|_| anyhow::anyhow!("Invalid document URI"))?;
        let timeout = Duration::from_millis(server.timeout_ms.unwrap_or(30000));
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(async {
            let mut cmd=tokio::process::Command::new(&server.command);
            #[cfg(windows)] cmd.creation_flags(0x08000000);
            let mut child=cmd.args(&server.args).current_dir(root).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
                .kill_on_drop(true).spawn().context("Cannot start language server")?;
            let (tx,rx)=tokio::sync::oneshot::channel();
            cancel.on_cancel(move||{let _=tx.send(());});
            let read=child.stdout.take().context("No stdout")?;
            let write=child.stdin.take().context("No stdin")?;
            let request=server.request(read,write,root_uri,uri,text);
            let result=tokio::select!{
                _=rx=>Err(anyhow::anyhow!("LSP cancelled")),
                response=tokio::time::timeout(timeout,request)=>response.context("LSP diagnostics timed out").and_then(|r|r),
            };
            if result.is_ok(){
                let _=tokio::time::timeout(Duration::from_millis(400),child.wait()).await;
            }
            let _=child.kill().await;
            result
        })
    }
}

enum Update {
    Report(lsp::PublishDiagnosticsParams),
    Refresh,
    Indexing(bool),
}

impl Server {
    async fn request(
        &self,
        input: impl tokio::io::AsyncRead + Unpin,
        output: impl tokio::io::AsyncWrite + Unpin,
        root: Url,
        uri: Url,
        text: &str,
    ) -> anyhow::Result<Option<String>> {
        let folders = vec![lsp::WorkspaceFolder { uri: root.clone(), name: "workspace".into() }];
        let (tx, mut updates) = mpsc::unbounded_channel();
        let (driver, socket) = MainLoop::new_client(|_| {
            let mut router = Router::new(tx);
            let workspace = folders.clone();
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
        let driver = driver.run_buffered(input.compat(), output.compat_write());
        tokio::pin!(driver);
        let params = serde_json::from_value(json!({
            "processId":std::process::id(),"rootUri":root,"workspaceFolders":folders,
            "capabilities":{"experimental":{"serverStatusNotification":true},
                "textDocument":{"publishDiagnostics":{"versionSupport":true},"diagnostic":{}},
                "workspace":{"configuration":true,"diagnostics":{"refreshSupport":true}}}
        }))?;
        let query = async {
            let caps = socket.request::<req::Initialize>(params).await?.capabilities;
            socket.notify::<notify::Initialized>(lsp::InitializedParams {})?;
            socket.notify::<notify::DidOpenTextDocument>(lsp::DidOpenTextDocumentParams {
                text_document: lsp::TextDocumentItem::new(uri.clone(), self.language_id.clone(), 1, text.into()),
            })?;
            if let Some(lsp::TextDocumentSyncCapability::Options(opts)) = caps.text_document_sync
                && let Some(save) = opts.save
                && !matches!(save, lsp::TextDocumentSyncSaveOptions::Supported(false))
            {
                let include =
                    matches!(save,lsp::TextDocumentSyncSaveOptions::SaveOptions(opts) if opts.include_text==Some(true));
                socket.notify::<notify::DidSaveTextDocument>(lsp::DidSaveTextDocumentParams {
                    text_document: lsp::TextDocumentIdentifier::new(uri.clone()),
                    text: include.then(|| text.to_owned()),
                })?;
            }
            let provider = caps.diagnostic_provider.map(|p| match p {
                lsp::DiagnosticServerCapabilities::Options(options) => options.identifier,
                lsp::DiagnosticServerCapabilities::RegistrationOptions(options) => {
                    options.diagnostic_options.identifier
                }
            });
            collect(&socket, &mut updates, &uri, provider).await
        };
        let result = tokio::select! {
            result=query=>result,
            end=&mut driver=>{end?;bail!("Language server closed before returning diagnostics")}
        };
        if result.is_ok() {
            let shutdown = async {
                socket.request::<req::Shutdown>(()).await?;
                socket.notify::<notify::Exit>(())?;
                std::future::pending::<async_lsp::Result<()>>().await
            };
            tokio::select! {
                _=&mut driver=>{},
                _=shutdown=>{},
                _=tokio::time::sleep(Duration::from_millis(400))=>{},
            }
        }
        result
    }
}

/// Some servers give an empty reply during startup, followed by a refresh
/// when indexing completes. Keep listening until that point or the deadline.
async fn collect(
    socket: &ServerSocket,
    updates: &mut mpsc::UnboundedReceiver<Update>,
    uri: &Url,
    provider: Option<Option<String>>,
) -> anyhow::Result<Option<String>> {
    let mut indexing = false;
    let mut query = provider.is_some();
    let mut empty = false;
    loop {
        if query && !indexing {
            query = false;
            let params = lsp::DocumentDiagnosticParams {
                text_document: lsp::TextDocumentIdentifier::new(uri.clone()),
                identifier: provider.clone().flatten(),
                previous_result_id: None,
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            };
            let report = socket.request::<req::DocumentDiagnosticRequest>(params).await?;
            if let lsp::DocumentDiagnosticReportResult::Report(lsp::DocumentDiagnosticReport::Full(report)) = report {
                if let Some(text) = format_items(&report.full_document_diagnostic_report.items) {
                    return Ok(Some(text));
                }
                empty = true;
            }
        }
        let update = if empty && !indexing {
            match tokio::time::timeout(Duration::from_millis(1500), updates.recv()).await {
                Ok(update) => update,
                Err(_) => return Ok(None),
            }
        } else {
            updates.recv().await
        };
        match update.context("Language server disconnected")? {
            Update::Refresh => query = provider.is_some(),
            Update::Indexing(active) => {
                indexing = active;
                query = !active && provider.is_some();
            }
            Update::Report(params) if params.uri == *uri && params.version.is_none_or(|n| n == 1) => {
                if let Some(text) = format_items(&params.diagnostics) {
                    return Ok(Some(text));
                }
                empty = true;
            }
            _ => {}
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
    #[tokio::test]
    async fn push_ignores_stale_versions_and_pull_reads_the_requested_document() {
        for pull in [false, true] {
            let uri = Url::parse("file:///project/main.rs").unwrap();
            let root = Url::parse("file:///project/").unwrap();
            let diagnostic = lsp::Diagnostic::new_simple(
                lsp::Range::new(lsp::Position::new(2, 4), lsp::Position::new(2, 5)),
                "wrong type".into(),
            );
            let (server, _) = MainLoop::new_server(|client| {
                let mut router = Router::new((client, diagnostic));
                router
                    .request::<req::Initialize, _>(move |_, _| async move {
                        let mut result = lsp::InitializeResult::default();
                        if pull {
                            result.capabilities.diagnostic_provider =
                                Some(lsp::DiagnosticServerCapabilities::Options(Default::default()))
                        }
                        Ok(result)
                    })
                    .notification::<notify::Initialized>(|_, _| ControlFlow::Continue(()))
                    .notification::<notify::DidOpenTextDocument>(move |(client, d), open| {
                        let uri = open.text_document.uri;
                        assert_eq!(open.text_document.text, "let x");
                        if !pull {
                            for version in [0, 1] {
                                let items = if version == 0 { vec![] } else { vec![d.clone()] };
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
                    })
                    .request::<req::Shutdown, _>(|_, _| async { Ok(()) })
                    .notification::<notify::Exit>(|_, _| ControlFlow::Break(Ok(())));
                router
            });
            let (a, b) = tokio::io::duplex(16384);
            let (rx, tx) = tokio::io::split(a);
            let (r, w) = tokio::io::split(b);
            let server = tokio::spawn(server.run_buffered(rx.compat(), tx.compat_write()));
            let config = Server {
                command: String::new(),
                args: vec![],
                extensions: vec![],
                language_id: "rust".into(),
                timeout_ms: None,
            };
            let answer = tokio::time::timeout(Duration::from_secs(3), config.request(r, w, root, uri, "let x"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(answer.as_deref(), Some("3:5 error wrong type"));
            server.await.unwrap().unwrap();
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
        let servers = Servers {
            servers: vec![Server {
                command: std::env::var("WNK_TEST_RUST_ANALYZER").unwrap(),
                args: vec![],
                language_id: "rust".into(),
                extensions: vec!["rs".into()],
                timeout_ms: Some(60000),
            }],
        };
        let diagnostics = servers.check(dir, &path, text, &Cancel::new()).unwrap().unwrap();
        assert!(diagnostics.contains("error"), "{diagnostics}");
    }
}
