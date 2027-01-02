use super::*;
use crate::Cancel;
use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::Path;
use std::time::Duration;

/// The fixture as a local server, with its credential written in the settings: such a value is not hidden.
pub(crate) fn settings(mode: &str) -> String {
    format!(
        r#"[servers.demo]
command = '{}'
args = ['--exact','mcp::tests::stdio_fixture','--nocapture','--quiet']
connect_timeout = 6
call_timeout = 3
operations = ['resources', 'prompts', 'skills', 'tasks']
env = {{ WNK_MCP_TEST_FIXTURE = '{mode}', TOKEN = 'example-secret' }}
"#,
        std::env::current_exe().unwrap().display()
    )
}

/// The same server as a project names it in its `.mcp.json`.
pub(crate) fn project(mode: &str) -> String {
    json!({"mcpServers": {"demo": {
        "command": std::env::current_exe().unwrap(),
        "args": ["--exact", "mcp::tests::stdio_fixture", "--nocapture", "--quiet"],
        "connect_timeout": 6,
        "call_timeout": 3,
        "env": {"WNK_MCP_TEST_FIXTURE": mode, "TOKEN": "example-secret"},
    }}})
    .to_string()
}

/// The same, with the credential in an environment variable, as a user keeps it.
fn referring(mode: &str) -> String {
    settings(mode).replace("TOKEN = 'example-secret'", "TOKEN = '${WNK_TEST_TOKEN}'")
}

fn variable(name: &str) -> Option<String> {
    (name == "WNK_TEST_TOKEN").then(|| "example-secret".to_owned())
}

const SKILL_URI: &str = "docs://skills/review/SKILL.md";
const SUPPORT_URI: &str = "docs://skills/review/guide.txt";
const SKILL_TEXT: &str = "---\nname: review\ndescription: Review a document\n---\nRead guide.txt";
fn skill() -> Value {
    use rmcp::model::SkillResource;
    json!({"uri":SKILL_URI,"frontmatter":{"name":"review","description":"Review a document"},"resources":[SkillResource::from_bytes(SKILL_URI,SKILL_TEXT.as_bytes()),SkillResource::from_bytes(SUPPORT_URI,b"notes")]})
}

fn task_state(status: &str) -> Value {
    json!({"taskId":"task-1","status":status,"resultType":"complete","createdAt":"2026-09-01T00:00:00Z","lastUpdatedAt":"2026-09-01T00:00:00Z","ttlMs":60000,"pollIntervalMs":50})
}

fn reply(req: &Value, mode: &str) -> Option<Value> {
    let id = req.get("id")?;
    let method = req["method"].as_str()?;
    let result = match method {
        "server/discover" if mode == "incompatible" => {
            json!({"resultType":"complete","supportedVersions":["2099-12-31"],"capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private"})
        }
        "server/discover" if mode.starts_with("task") => {
            json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{},"extensions":{"io.modelcontextprotocol/tasks":{}}},"ttlMs":0,"cacheScope":"private"})
        }
        "tools/call" if mode.starts_with("task") => {
            assert!(req["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"]["io.modelcontextprotocol/tasks"].is_object());
            let mut state = task_state("working");
            state["resultType"] = json!("task");
            state
        }
        "tasks/get" if mode == "task_failed" => {
            let mut state = task_state("failed");
            state["error"] = json!({"code":-32603,"message":"failed example-secret"});
            state
        }
        "tasks/get" if mode == "task_wait" => task_state("working"),
        "tasks/get" => {
            assert_eq!(req["params"]["taskId"], "task-1");
            if Path::new("updated").exists() && Path::new("lag").exists() {
                let mut state = task_state("completed");
                state["result"] = json!({"content":[{"type":"text","text":"finished example-secret"}],"structuredContent":{"done":true}});
                state
            } else {
                if Path::new("updated").exists() {
                    std::fs::write("lag", "1").unwrap();
                }
                let mut state = task_state("input_required");
                state["inputRequests"] = json!({"confirm":{"method":"elicitation/create","params":{"mode":"form","message":"Choose","requestedSchema":{"type":"object","properties":{"go":{"type":"boolean"}},"required":["go"]}}}});
                state
            }
        }
        "tasks/update" => {
            assert_eq!(req["params"]["inputResponses"]["confirm"]["content"]["go"], true);
            std::fs::write("updated", "1").unwrap();
            json!({"resultType":"complete"})
        }
        "tasks/cancel" => {
            assert_eq!(req["params"]["taskId"], "task-1");
            json!({"resultType":"complete"})
        }
        "server/discover" if matches!(mode, "changes" | "deaf") => {
            json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{"listChanged":true}},"ttlMs":60000,"cacheScope":"private"})
        }
        "server/discover" if mode == "earlier" => {
            return Some(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"unsupported"}}));
        }
        "server/discover" if mode == "resources" => {
            json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"resources":{}},"ttlMs":0,"cacheScope":"private"})
        }
        "resources/list" => json!({"resources":[{"uri":"docs://one","name":"intro"}],"nextCursor":"p2"}),
        "resources/templates/list" => json!({"resourceTemplates":[{"uriTemplate":"docs://{name}","name":"docs"}]}),
        "server/discover" if matches!(mode, "skills" | "corrupt") => {
            json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"resources":{},"extensions":{"io.modelcontextprotocol/skills":{"directoryRead":true}}},"ttlMs":0,"cacheScope":"private"})
        }
        "skills/list" => json!({"skills":[skill()]}),
        "skills/get" => json!({"skill":skill()}),
        "resources/directory/read" => json!({"resources":[{"uri":SUPPORT_URI,"name":"guide.txt"}]}),
        "resources/read" if matches!(mode, "skills" | "corrupt") => {
            let uri = &req["params"]["uri"];
            let text = if mode == "corrupt" {
                "wrong"
            } else if uri == SKILL_URI {
                SKILL_TEXT
            } else {
                "notes"
            };
            json!({"contents":[{"uri":uri,"text":text}]})
        }
        "resources/read" => {
            json!({"contents":[{"uri":req["params"]["uri"],"text":"hello example-secret"},{"uri":"docs://raw","blob":"c2VjcmV0"}]})
        }
        "server/discover" if mode == "prompts" => {
            json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"prompts":{}},"ttlMs":0,"cacheScope":"private"})
        }
        "prompts/list" => json!({"prompts":[{"name":"summarize","arguments":[{"name":"topic","required":true}]}]}),
        "prompts/get" => {
            json!({"messages":[{"role":"user","content":{"type":"text","text":req["params"]["arguments"]["topic"]}},{"role":"assistant","content":{"type":"text","text":"example-secret"}}]})
        }
        "server/discover" => {
            json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private"})
        }
        "tools/list" if mode == "changes" => {
            let name = if Path::new("changed").exists() { "next" } else { "echo" };
            json!({"tools":[{"name":name,"inputSchema":{"type":"object"}}],"ttlMs":60000,"cacheScope":"private"})
        }
        "tools/list" if matches!(mode, "fresh" | "stale") => {
            json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}],"ttlMs":if mode=="fresh"{60000}else{0},"cacheScope":"private"})
        }
        "tools/list" if mode == "catalog" => {
            let mut tools:Vec<_>=(0..40).map(|n|json!({"name":format!("lookup_{n:02}"),"description":"Look up a record by code","inputSchema":{"type":"object","properties":{"code":{"type":"integer"}}}})).collect();
            tools.push(json!({"name":"create.ticket","description":"Open a new issue for example-secret","inputSchema":{"type":"object","properties":{"title":{"type":"string"}}}}));
            tools.push(json!({"name":"private","description":"Internal tool","inputSchema":{"type":"object"}}));
            json!({"tools":tools})
        }
        "tools/list" if req["params"]["cursor"].is_null() && mode == "odd" => {
            let plain = json!({"type":"object"});
            json!({"tools":[
                {"name":"","inputSchema":plain},
                {"name":"echo","inputSchema":plain},
                {"name":"echo","description":"again","inputSchema":plain},
                {"name":"bell\u{7}","inputSchema":plain},
                {"name":"example-secret","inputSchema":plain},
            ],"nextCursor":"two"})
        }
        "tools/list" if req["params"]["cursor"].is_null() || mode == "loop" => {
            json!({"tools":[{"name":"echo","description":"return example-secret","inputSchema":{"type":"object"}}],"nextCursor":"two"})
        }
        "tools/list" => json!({"tools":[{"name":"echo.2","inputSchema":{"type":"object"}}]}),
        "tools/call" if matches!(mode, "form" | "url") && req["params"]["requestState"].is_null() => {
            let params = if mode == "form" {
                json!({"mode":"form","message":"Where to?\nCity example-secret","requestedSchema":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}})
            } else {
                json!({"mode":"url","message":"Review","url":"https://example.com/approve","elicitationId":"approval"})
            };
            json!({"resultType":"input_required","inputRequests":{"details":{"method":"elicitation/create","params":params}},"requestState":"round-2"})
        }
        "tools/call" if matches!(mode, "form" | "url") => {
            let response = &req["params"]["inputResponses"]["details"];
            let status = if response["content"]["city"] == "Taipei" {
                "city received"
            } else {
                response["action"].as_str().unwrap_or("missing")
            };
            json!({"resultType":"complete","content":[{"type":"text","text":status}]})
        }
        "tools/call" if mode == "images" => json!({"content":[
            {"type":"image","mimeType":"image/png","data":"c2VjcmV0"},
            {"type":"image","mimeType":"image/gif","data":"iVBORw0KGgo="},
            {"type":"image","mimeType":"image/png","data":"invalid!"},
            {"type":"image","mimeType":"image/png","data":"iVBORw0KGgo="},
            {"type":"text","text":"diagram"}]}),
        "tools/call" if mode == "oversize" => json!({"content":[{"type":"text","text":"字".repeat(20000)}]}),
        "tools/call" => {
            json!({"content":[{"type":"text","text":"reply example-secret"}],"structuredContent":{"echo":req["params"]["arguments"]},"isError":mode=="failed"})
        }
        _ => return None,
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

// Run this test alone as a separate process. Its working directory belongs to the parent test.
#[test]
fn stdio_fixture() {
    let Ok(mode) = std::env::var("WNK_MCP_TEST_FIXTURE") else { return };
    assert_eq!(std::env::var("TOKEN").unwrap(), "example-secret");
    let guard = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open("active").unwrap();
    guard.lock().unwrap();
    assert!(std::env::var_os("WNK_HARNESS_DEV_API_KEY").is_none());
    println!();
    let mut subscription = Value::Null;
    for line in std::io::stdin().lock().lines() {
        let req: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let mut log = std::fs::OpenOptions::new().create(true).append(true).open("trace").unwrap();
        writeln!(log, "{}", req["method"]).unwrap();
        drop(log);
        if mode == "paired" && req["method"] == "tools/list" && Path::new("refresh").exists() {
            std::fs::write("waiting", "1").unwrap();
            let other = if std::env::current_dir().unwrap().ends_with("a") { "../b/waiting" } else { "../a/waiting" };
            for _ in 0..200 {
                if Path::new(other).exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(Path::new(other).exists(), "both requests must be sent before either can finish");
        }
        if mode == "deaf" && req["method"] == "subscriptions/listen" {
            continue;
        }
        if req["method"] == "subscriptions/listen" {
            subscription = json!({"io.modelcontextprotocol/subscriptionId":req["id"]});
            println!(
                "{}",
                json!({"jsonrpc":"2.0","method":"notifications/subscriptions/acknowledged","params":{"_meta":subscription,"notifications":req["params"]["notifications"]}})
            );
            continue;
        }
        if mode == "changes" && req["method"] == "tools/call" {
            std::fs::write("changed", "yes").unwrap();
            println!(
                "{}",
                json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed","params":{"_meta":subscription}})
            );
        }
        if mode == "progress" && req["method"] == "tools/call" {
            let current = req["params"]["_meta"]["progressToken"].clone();
            for (token, n) in [(json!("other"), 1), (current.clone(), 2), (current, 1)] {
                println!(
                    "{}",
                    json!({"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":token,"progress":n,"total":4,"message":"working example-secret"}})
                );
            }
        }
        if mode == "disconnect" && req["method"] == "tools/call" {
            return;
        }
        if mode == "silent" || (mode == "hang" && req["method"] == "tools/call") {
            std::thread::sleep(Duration::from_secs(30));
        }
        if let Some(msg) = reply(&req, &mode) {
            println!("{msg}");
        }
    }
    std::fs::write("closed", "done").unwrap();
}

pub(crate) fn open(text: &str, folder: &Path) -> Result<Connection, Error> {
    Config::parse(text)?.resolve("demo", folder, &variable)?.allow().connect(&Cancel::new())
}

#[test]
fn a_connection_pages_and_closes_without_calling_a_tool() {
    let dir = crate::test_temp::case();
    let connection = open(&referring("modern"), dir.path()).unwrap();
    assert_eq!(connection.tools().len(), 2);
    assert!(!connection.tools()[0].description.contains("example-secret"));
    drop(connection);
    let trace = std::fs::read_to_string(dir.path().join("trace")).unwrap();
    assert_eq!(trace.matches("tools/list").count(), 2);
    assert!(!trace.contains("tools/call"));
    assert!(dir.path().join("closed").exists());
}

#[test]
fn a_tool_with_a_name_that_cannot_be_used_is_left_out_and_the_others_stay() {
    let dir = crate::test_temp::case();
    let connection = open(&referring("odd"), dir.path()).unwrap();
    let tools = connection.tools();
    assert_eq!(tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["echo", "echo.2"]);
    assert_eq!(tools[0].description, "");
}

#[test]
fn duplicate_pages_are_not_accepted() {
    let dir = crate::test_temp::case();
    assert!(matches!(open(&settings("loop"), dir.path()), Err(Error::List(_))));
}

#[test]
fn rejects_an_unsupported_protocol_before_listing_tools() {
    let dir = crate::test_temp::case();
    assert!(matches!(open(&settings("incompatible"), dir.path()), Err(Error::Version | Error::Handshake(_))));
    assert!(!std::fs::read_to_string(dir.path().join("trace")).unwrap().contains("tools/list"));
}

#[test]
fn a_server_of_an_earlier_protocol_is_told_so_and_not_tried_with_its_handshake() {
    let dir = crate::test_temp::case();
    assert!(matches!(open(&settings("earlier"), dir.path()), Err(Error::Version)));
    assert_eq!(std::fs::read_to_string(dir.path().join("trace")).unwrap().trim(), "\"server/discover\"");
}

#[test]
fn large_unicode_results_fit_the_tool_budget() {
    let dir = crate::test_temp::case();
    let conn = open(&settings("oversize"), dir.path()).unwrap();
    let reply = conn.call("echo", &json!({}), &Cancel::new()).unwrap();
    // Both ends are kept, as those of a command are.
    assert!(reply.output.starts_with('字') && reply.output.ends_with('字'));
    assert!(reply.output.contains("[... omitted 8000 chars ...]"));
    assert_eq!(reply.output.matches('字').count(), 12000);
}

#[test]
fn a_dropped_connection_does_not_repeat_a_call() {
    let dir = crate::test_temp::case();
    let conn = open(&settings("disconnect"), dir.path()).unwrap();
    assert!(matches!(conn.call("echo", &json!({}), &Cancel::new()), Err(Error::Call(_))));
    // Nothing more is sent on a connection that ended, and that is said for what it is.
    assert!(matches!(conn.call("echo", &json!({}), &Cancel::new()), Err(Error::Closed)));
    assert_eq!(std::fs::read_to_string(dir.path().join("trace")).unwrap().matches("tools/call").count(), 1);
}

#[test]
fn call_filters_and_redacts_even_on_tool_failure() {
    let dir = crate::test_temp::case();
    let connection = open(&(referring("failed") + "allowed_tools=['echo']"), dir.path()).unwrap();
    let cancel = Cancel::new();
    assert_eq!(connection.tools().len(), 1);
    assert!(matches!(connection.call("echo.2", &json!({}), &cancel), Err(Error::Forbidden)));
    let call = connection.call("echo", &json!({"id":"ok"}), &cancel).unwrap();
    assert!(call.failed && call.output.contains("ok") && !call.output.contains("example-secret"));
    assert_eq!(std::fs::read_to_string(dir.path().join("trace")).unwrap().matches("tools/call").count(), 1);
}

#[test]
fn http_accepts_json_and_event_streams_without_replaying_an_expired_call() {
    use std::io::{BufReader, Read};
    use std::net::TcpListener;
    for expire in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let mut methods = Vec::new();
            for stream in listener.incoming().take(4) {
                let mut stream = stream.unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut input = BufReader::new(&stream);
                let mut len = 0;
                let mut auth = false;
                loop {
                    let mut line = String::new();
                    assert_ne!(input.read_line(&mut line).unwrap(), 0);
                    if line.trim().is_empty() {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(n) = lower.strip_prefix("content-length: ") {
                        len = n.trim().parse().unwrap();
                    }
                    auth |= lower.trim() == "authorization: bearer example-secret";
                }
                assert!(auth);
                let mut body = vec![0; len];
                input.read_exact(&mut body).unwrap();
                let req: Value = serde_json::from_slice(&body).unwrap();
                let method = req["method"].as_str().unwrap();
                methods.push(method.to_owned());
                let msg = reply(&req, "modern").unwrap();
                let (status, content_type, body) = match method {
                    "tools/call" if expire => ("404 Not Found", "text/plain", "example-secret".to_owned()),
                    "tools/list" => ("200 OK", "text/event-stream", format!("event: message\ndata: {msg}\n\n")),
                    _ => ("200 OK", "application/json", msg.to_string()),
                };
                write!(stream,"HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
            }
            methods
        });
        let text = format!(
            "[servers.demo]\nurl='http://{addr}/mcp'\nheaders={{Authorization='Bearer ${{WNK_TEST_TOKEN}}'}}\nconnect_timeout=5"
        );
        let conn = open(&text, Path::new(".")).unwrap();
        let result = conn.call("echo", &json!({"x":1}), &Cancel::new());
        if expire {
            // The reason is what the server said, without the credential that it repeated.
            let Err(Error::Call(why)) = result else { panic!("an expired session is a failure") };
            assert!(!why.contains("example-secret"), "{why}");
        } else {
            let output = result.unwrap().output;
            assert!(!output.contains("example-secret") && output.contains("redacted"));
        }
        assert_eq!(worker.join().unwrap(), ["server/discover", "tools/list", "tools/list", "tools/call"]);
    }
}

#[test]
fn a_timeout_or_stop_does_not_replay_the_call() {
    for stop in [false, true] {
        let dir = crate::test_temp::case();
        let conn = open(&settings("hang").replace("call_timeout = 3", "call_timeout = 1"), dir.path()).unwrap();
        let cancel = Cancel::new();
        let trace = dir.path().join("trace");
        let result = std::thread::scope(|scope| {
            if stop {
                scope.spawn(|| {
                    for _ in 0..150 {
                        if std::fs::read_to_string(&trace).unwrap_or_default().contains("tools/call") {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    cancel.cancel();
                });
            }
            conn.call("echo", &json!({}), &cancel)
        });
        assert!(matches!((stop, result), (true, Err(Error::Stopped)) | (false, Err(Error::Timeout))));
        // A host that keeps connections sees that this one has to be made anew.
        assert!(!conn.is_open());
        drop(conn);
        check_released(dir.path());
        assert_eq!(std::fs::read_to_string(trace).unwrap().matches("tools/call").count(), 1);
    }
}

#[test]
fn agent_asks_about_the_original_tool_and_skips_denied_or_superseded_calls() {
    use crate::turn::engine::tests::ScriptedTransport;
    use crate::{Action, Engine, Event, Request};
    use std::sync::{Arc, mpsc};

    for decision in ["allow", "deny", "steer"] {
        let dir = crate::test_temp::case();
        std::fs::write(
            dir.path().join("models.toml"),
            "[providers.mock]\nbase_url='http://localhost/v1'\n[[providers.mock.models]]\nid='test'",
        )
        .unwrap();
        let call = r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"a","function":{"name":"demo__echo_2","arguments":"{\"x\":2}"}}]}}]}"#;
        let done = r#"data: {"choices":[{"delta":{"content":"done"}}]}"#;
        let provider = Arc::new(ScriptedTransport::new(vec![call.into(), done.into()]));
        let engine = Engine::in_folder(dir.path()).with_transport(provider.clone());
        let tools = std::sync::Arc::new(open(&referring("mocked"), dir.path()).unwrap())
            .agent_tools(&mut engine.tool_names().map(String::from).collect());
        let (tx, rx) = mpsc::channel();
        let req = Request { prompt: "test".into(), workspace: Some(dir.path().into()), ..Default::default() };
        let handle = engine.start_with(req, tools, Box::new(move |event| tx.send(event).unwrap()));
        let mut asked = 0;
        loop {
            match rx.recv_timeout(Duration::from_secs(8)).unwrap() {
                Event::NeedsApproval(ask) => {
                    asked += 1;
                    assert_eq!(ask.action, Action::Tool { source: "demo".into(), name: "echo.2".into() });
                    if decision == "steer" {
                        assert!(handle.steer("1", "stop using tools"));
                    } else {
                        handle.answer(&ask.id, decision == "allow");
                    }
                }
                Event::Failed(why) => panic!("{why}"),
                Event::Done { .. } => break,
                _ => {}
            }
        }
        assert_eq!(asked, 1);
        let trace = std::fs::read_to_string(dir.path().join("trace")).unwrap();
        assert_eq!(trace.matches("tools/call").count(), usize::from(decision == "allow"));
        let sent = provider.requests.lock().unwrap();
        assert_eq!(sent[1]["messages"].to_string().contains("[redacted]"), decision == "allow");
        assert!(!sent[1].to_string().contains("example-secret"));
    }
}

#[test]
fn only_a_later_batch_can_call_a_match_and_it_still_needs_original_tool_approval() {
    use crate::turn::engine::tests::{answer, scripted, tool};
    use crate::{Action, Event};
    use std::sync::{Arc, mpsc};
    for allow in [false, true] {
        let batch = json!({"tool_calls":[
            {"index":0,"id":"a","function":{"name":"search_tools","arguments":json!({"query":"open issue","limit":1}).to_string()}},
            {"index":1,"id":"b","function":{"name":"demo__create_ticket","arguments":"{}"}}
        ]});
        let (engine, transport, request) = scripted(vec![
            answer(batch, "tool_calls"),
            tool("demo__create_ticket", json!({"title":"example"})),
            answer(json!({"content":"done"}), "stop"),
        ]);
        let dir = crate::test_temp::case();
        let connection = Arc::new(open(&referring("catalog"), dir.path()).unwrap());
        let tools = connection.agent_tools(&mut engine.tool_names().map(str::to_owned).collect());
        let (tx, rx) = mpsc::channel();
        let turn = engine.start_with(request, tools, Box::new(move |ev| drop(tx.send(ev))));
        let mut approvals = Vec::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(8)).unwrap() {
                Event::NeedsApproval(ask) => {
                    turn.answer(&ask.id, allow);
                    approvals.push(ask);
                }
                Event::Failed(error) => panic!("{error}"),
                Event::Done { .. } => break,
                _ => {}
            }
        }
        // The lookup is not asked about. The call of what it found is.
        assert_eq!(approvals.len(), 1);
        assert_eq!(approvals[0].action, Action::Tool { source: "demo".into(), name: "create.ticket".into() });
        let trace = std::fs::read_to_string(dir.path().join("trace")).unwrap();
        assert_eq!(trace.matches("tools/call").count(), usize::from(allow));
        let sent = transport.requests.lock().unwrap();
        assert!(sent[0]["tools"].to_string().contains("search_tools"));
        assert!(!sent[0].to_string().contains("demo__"));
        assert_eq!(sent[1]["messages"][0], sent[0]["messages"][0]);
        assert!(sent[1]["messages"].to_string().contains("unknown tool demo__create_ticket"));
        assert!(sent[1]["tools"].to_string().contains("demo__create_ticket"));
        assert!(!sent[1]["tools"].to_string().contains("demo__lookup"));
        assert!(sent[1]["tools"].to_string().contains("[redacted]"));
        assert!(!sent.iter().any(|r| r.to_string().contains("example-secret")));
        assert_eq!(sent[2]["tools"], sent[1]["tools"]);
    }
}

// A blocked fixture cannot release this lock voluntarily for 30 seconds.
fn check_released(path: &Path) {
    let guard = std::fs::OpenOptions::new().write(true).open(path.join("active")).unwrap();
    for _ in 0..100 {
        if guard.try_lock().is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("MCP program still alive after client shutdown");
}

#[test]
fn cancelled_startup_releases_an_unresponsive_program() {
    let dir = crate::test_temp::case();
    let config = Config::parse(&settings("silent")).unwrap();
    let plan = config.resolve("demo", dir.path(), &variable).unwrap().allow();
    let cancel = Cancel::new();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..300 {
                if dir.path().join("trace").exists() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            cancel.cancel();
        });
        assert!(matches!(plan.connect(&cancel), Err(Error::Stopped)));
    });
    check_released(dir.path());
}

#[test]
fn resource_operations_are_lazy_filtered_and_redacted() {
    let dir = crate::test_temp::case();
    let conn = open(&(referring("resources") + "disabled_tools = ['resources/templates/list']\n"), dir.path()).unwrap();
    let cancel = Cancel::new();
    assert_eq!(conn.tools().len(), 2);
    assert!(!std::fs::read_to_string(dir.path().join("trace")).unwrap().contains("resources/"));
    assert!(matches!(conn.call("resources/templates/list", &json!({}), &cancel), Err(Error::Forbidden)));
    let page = conn.call("resources/list", &json!({}), &cancel).unwrap();
    assert!(page.output.contains("docs://one") && page.output.contains("p2"));
    assert!(matches!(conn.call("resources/read", &json!({}), &cancel), Err(Error::Format { .. })));
    let result = conn.call("resources/read", &json!({"uri":"docs://two"}), &cancel).unwrap();
    // The text is as the server gave it, under its address, and not a string inside JSON.
    assert!(result.output.starts_with("docs://two\n\nhello [redacted]\n\ndocs://raw\n\n[binary"), "{}", result.output);
    assert!(!result.output.contains("example-secret") && !result.output.contains("c2VjcmV0"));
    drop(conn);
    let conn = open(&settings("resources"), dir.path()).unwrap();
    assert!(conn.call("resources/templates/list", &json!({}), &cancel).unwrap().output.contains("docs://{name}"));
}

#[test]
fn a_method_of_the_protocol_is_a_tool_only_where_the_settings_name_its_group() {
    let dir = crate::test_temp::case();
    let named = |groups: &str| {
        let all = "operations = ['resources', 'prompts', 'skills', 'tasks']";
        open(&settings("resources").replace(all, groups), dir.path()).unwrap().tools().len()
    };
    assert_eq!(named(""), 0);
    assert_eq!(named("operations = ['prompts', 'tasks']"), 0);
    assert_eq!(named("operations = ['resources']"), 3);
}

#[test]
fn prompts_keep_roles_in_tool_data_and_validate_arguments() {
    let dir = crate::test_temp::case();
    let conn = open(&referring("prompts"), dir.path()).unwrap();
    let cancel = Cancel::new();
    assert!(conn.call("prompts/list", &json!({}), &cancel).unwrap().output.contains("summarize"));
    let render = |v: Value| conn.call("prompts/get", &json!({"name":"summarize","arguments":{"topic":v}}), &cancel);
    assert!(matches!(render(json!(false)), Err(Error::Format { .. })));
    let result = render(json!("Rust")).unwrap();
    assert!(!result.output.contains("example-secret"));
    let value: Value = serde_json::from_str(&result.output).unwrap();
    assert_eq!(value["messages"][0]["content"]["text"], "Rust");
    assert_eq!(value["messages"][1]["role"], "assistant");
    assert_eq!(std::fs::read_to_string(dir.path().join("trace")).unwrap().matches("prompts/get").count(), 1);
}

#[test]
fn image_bytes_are_separate_from_text_and_their_signature_says_what_they_are() {
    let dir = crate::test_temp::case();
    let conn = open(&settings("images"), dir.path()).unwrap();
    let (out, bytes) = conn.call_with("echo", &json!({}), &Cancel::new(), &mut |_| None).unwrap();
    // The first is no picture, whatever the server calls it. The second is one, under a wrong name.
    assert_eq!(bytes.unwrap(), b"\x89PNG\r\n\x1a\n");
    assert_eq!(out.output.matches("omitted").count(), 3);
    assert_eq!(out.output.matches("[MCP image]").count(), 1);
    assert!(out.output.contains("diagram") && !out.output.contains("iVBOR"));
    assert!(!conn.call("echo", &json!({}), &Cancel::new()).unwrap().output.contains("iVBOR"));
}

#[test]
fn multi_round_input_goes_to_the_approved_call_only() {
    use crate::{
        Event,
        turn::engine::tests::{answer, scripted, tool},
    };
    use std::sync::{Arc, mpsc};
    let dir = crate::test_temp::case();
    let conn = Arc::new(open(&referring("form"), dir.path()).unwrap());
    let cancel = Cancel::new();
    assert_eq!(conn.call("echo", &json!({}), &cancel).unwrap().output, "decline");
    let (engine, transport, request) =
        scripted(vec![tool("demo__echo", json!({})), answer(json!({"content":"done"}), "stop")]);
    let (tx, rx) = mpsc::channel();
    let turn = engine.with_user_input(true).start_with(
        request,
        conn.agent_tools(&mut Default::default()),
        Box::new(move |e| drop(tx.send(e))),
    );
    let mut asked = 0;
    loop {
        match rx.recv_timeout(Duration::from_secs(8)).unwrap() {
            Event::NeedsApproval(a) => turn.answer(&a.id, true),
            Event::NeedsInput(q) => {
                assert!(q.question.contains("Where to? City") && !q.question.contains("example-secret"));
                asked += 1;
                assert!(turn.respond(&q.id, Some("Taipei")));
            }
            Event::Failed(e) => panic!("{e}"),
            Event::Done { .. } => break,
            _ => {}
        }
    }
    assert_eq!(asked, 1);
    let sent = transport.requests.lock().unwrap();
    assert!(sent[1].to_string().contains("city received"));
    assert!(!sent[1].to_string().contains("Taipei"));
}

#[test]
fn url_elicitation_requires_explicit_completion() {
    use crate::tools::ToolEvent;
    let dir = crate::test_temp::case();
    let conn = open(&settings("url"), dir.path()).unwrap();
    let out = conn
        .call_with("echo", &json!({}), &Cancel::new(), &mut |event| match event {
            ToolEvent::FileRead { .. }
            | ToolEvent::Output { .. }
            | ToolEvent::Progress { .. }
            | ToolEvent::Task { .. } => None,
            ToolEvent::Input { question, options } => {
                assert!(question.contains("https://example.com/approve"));
                Some(options[0].clone())
            }
        })
        .unwrap();
    assert_eq!(out.0.output, "accept");
}

#[test]
fn catalog_ttl_is_scoped_to_one_connection_and_refresh_preserves_the_program() {
    for (mode, requests) in [("fresh", 1), ("stale", 2)] {
        let dir = crate::test_temp::case();
        let first = open(&settings(mode), dir.path()).unwrap();
        let next = first.refreshed(&Cancel::new()).unwrap();
        drop(first);
        let trace = || std::fs::read_to_string(dir.path().join("trace")).unwrap();
        assert_eq!(trace().matches("tools/list").count(), requests);
        assert_eq!(trace().matches("server/discover").count(), 1);
        assert!(next.call("echo", &json!({}), &Cancel::new()).is_ok());
        drop(next);
        drop(open(&settings(mode), dir.path()).unwrap());
        assert_eq!(trace().matches("tools/list").count(), requests + 1);
    }
}

#[test]
fn a_recheck_that_was_stopped_leaves_the_connection_and_its_program() {
    let dir = crate::test_temp::case();
    let first = open(&settings("stale"), dir.path()).unwrap();
    let stopped = Cancel::new();
    stopped.cancel();
    assert!(matches!(first.refreshed(&stopped), Err(Error::Stopped)));
    assert!(first.is_open());
    assert!(first.call("echo", &json!({}), &Cancel::new()).is_ok());
    assert_eq!(first.refreshed(&Cancel::new()).unwrap().tools().len(), 1);
    drop(first);
    assert_eq!(std::fs::read_to_string(dir.path().join("trace")).unwrap().matches("server/discover").count(), 1);
}

#[test]
fn list_change_invalidates_a_fresh_page_at_the_next_turn() {
    let dir = crate::test_temp::case();
    let first = open(&settings("changes"), dir.path()).unwrap();
    let cancel = Cancel::new();
    first.call("echo", &json!({}), &cancel).unwrap();
    let next = first.refreshed(&cancel).unwrap();
    assert_eq!(first.tools()[0].name, "echo");
    assert_eq!(next.tools()[0].name, "next");
    assert!(matches!(next.call("echo", &json!({}), &cancel), Err(Error::Forbidden)));
    let trace = std::fs::read_to_string(dir.path().join("trace")).unwrap();
    assert_eq!(trace.matches("subscriptions/listen").count(), 1);
    assert_eq!(trace.matches("tools/list").count(), 2);
}

#[test]
fn a_server_that_takes_no_subscription_is_asked_for_one_once() {
    let dir = crate::test_temp::case();
    let first = open(&settings("deaf"), dir.path()).unwrap();
    let cancel = Cancel::new();
    let next = first.refreshed(&cancel).unwrap().refreshed(&cancel).unwrap();
    assert!(next.call("echo.2", &json!({}), &cancel).is_ok());
    let trace = std::fs::read_to_string(dir.path().join("trace")).unwrap();
    assert_eq!(trace.matches("subscriptions/listen").count(), 1);
}

#[test]
fn progress_of_the_call_under_way_only_rises_and_stays_out_of_model_history() {
    use crate::{
        Event,
        turn::engine::tests::{answer, scripted, tool},
    };
    use std::sync::{Arc, mpsc};
    let dir = crate::test_temp::case();
    let conn = Arc::new(open(&referring("progress"), dir.path()).unwrap());
    let (engine, transport, request) =
        scripted(vec![tool("demo__echo", json!({})), answer(json!({"content":"done"}), "stop")]);
    let (tx, rx) = mpsc::channel();
    let turn =
        engine.start_with(request, conn.agent_tools(&mut Default::default()), Box::new(move |e| drop(tx.send(e))));
    let mut progress = Vec::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(8)).unwrap() {
            Event::NeedsApproval(a) => turn.answer(&a.id, true),
            Event::ToolProgress { progress: p, total, message, .. } => progress.push((p, total, message.unwrap())),
            Event::Failed(e) => panic!("{e}"),
            Event::Done { .. } => break,
            _ => {}
        }
    }
    // A connection runs one call at a time: what is reported is about it. A step back is not told.
    let said = |n| (n, Some(4.), "working [redacted]".to_owned());
    assert_eq!(progress, vec![said(1.), said(2.)]);
    assert!(!transport.requests.lock().unwrap()[1].to_string().contains("working [redacted]"));
}

#[test]
fn remote_skills_are_read_on_demand_and_verified() {
    let dir = crate::test_temp::case();
    let cancel = Cancel::new();
    let conn = open(&settings("skills"), dir.path()).unwrap();
    let uri = json!({"uri":SKILL_URI});
    assert!(conn.call("skills/list", &json!({}), &cancel).unwrap().output.contains("review"));
    assert!(conn.call("skills/get", &uri, &cancel).unwrap().output.contains("sha256:"));
    assert!(!std::fs::read_to_string(dir.path().join("trace")).unwrap().contains("resources/read"));
    let entry = conn.call("skills/read", &uri, &cancel).unwrap().output;
    assert_eq!(entry, format!("{SKILL_URI} (size and digest verified)\n\n{SKILL_TEXT}"));
    let support = json!({"uri":SKILL_URI,"resource":"guide.txt"});
    assert!(conn.call("skills/read", &support, &cancel).unwrap().output.contains("notes"));
    assert!(
        conn.call("resources/directory/read", &json!({"uri":"docs://skills/review/"}), &cancel)
            .unwrap()
            .output
            .contains("guide.txt")
    );
    assert!(matches!(
        conn.call("skills/read", &json!({"uri":SKILL_URI,"resource":"docs://other"}), &cancel),
        Err(Error::Forbidden)
    ));
    drop(conn);
    assert_eq!(std::fs::read_to_string(dir.path().join("trace")).unwrap().matches("skills/get").count(), 1);
    let conn = open(&settings("corrupt"), dir.path()).unwrap();
    assert!(matches!(conn.call("skills/read", &support, &cancel), Err(Error::Format { .. })));
    drop(conn);
    let conn = open(&(settings("skills") + "disabled_tools=['resources/read']\n"), dir.path()).unwrap();
    assert!(matches!(conn.call("skills/read", &uri, &cancel), Err(Error::Forbidden)));
}

#[test]
fn server_tasks_keep_their_id_and_answer_a_lagging_input_once() {
    use crate::tools::ToolEvent;
    let dir = crate::test_temp::case();
    let conn = open(&referring("task"), dir.path()).unwrap();
    let cancel = Cancel::new();
    let mut asked = 0;
    let mut states = Vec::new();
    let (reply, _) = conn
        .call_with("echo", &json!({}), &cancel, &mut |e| match e {
            ToolEvent::Input { .. } => {
                asked += 1;
                Some("true".into())
            }
            ToolEvent::Task { task_id, status, .. } => {
                assert_eq!(task_id, "task-1");
                states.push(status);
                None
            }
            _ => None,
        })
        .unwrap();
    assert!(!reply.failed && reply.output.contains("finished [redacted]") && reply.output.contains("done"));
    assert_eq!(asked, 1);
    use crate::tools::TaskStatus::{Completed, InputRequired, Working};
    assert_eq!(states, [Working, InputRequired, Completed]);
    drop(conn);
    let resumed = open(&referring("task"), dir.path()).unwrap();
    assert!(resumed.call("tasks/get", &json!({"taskId":"task-1"}), &cancel).unwrap().output.contains("finished"));
    let trace = std::fs::read_to_string(dir.path().join("trace")).unwrap();
    assert_eq!(trace.matches("tools/call").count(), 1);
    assert_eq!(trace.matches("tasks/update").count(), 1);
    assert_eq!(trace.matches("tasks/get").count(), 4);
}

#[test]
fn stopping_an_active_task_requests_remote_cancellation_once() {
    let dir = crate::test_temp::case();
    let conn = open(&settings("task_wait"), dir.path()).unwrap();
    let cancel = Cancel::new();
    let result = conn.call_with("echo", &json!({}), &cancel, &mut |event| {
        if matches!(event, crate::tools::ToolEvent::Task { .. }) {
            cancel.cancel();
        }
        None
    });
    assert!(matches!(result, Err(Error::Stopped)));
    let trace = std::fs::read_to_string(dir.path().join("trace")).unwrap();
    assert_eq!(trace.matches("tasks/cancel").count(), 1);
    assert_eq!(trace.matches("tools/call").count(), 1);
}

#[test]
fn the_failure_of_a_task_is_a_failed_result_without_credentials() {
    let dir = crate::test_temp::case();
    let conn = open(&referring("task_failed"), dir.path()).unwrap();
    let failed = conn.call("echo", &json!({}), &Cancel::new()).unwrap();
    assert!(failed.failed && failed.output.contains("[redacted]") && !failed.output.contains("example-secret"));
}

#[test]
fn refreshes_are_dispatched_together_and_returned_in_order() {
    let dir = crate::test_temp::case();
    let cancel = Cancel::new();
    let mut plans = Vec::new();
    for name in ["a", "b"] {
        let path = dir.path().join(name);
        std::fs::create_dir(&path).unwrap();
        let text = settings("paired");
        let conn = open(&text, &path).unwrap();
        std::fs::write(path.join("refresh"), "1").unwrap();
        let plan = Config::parse(&text).unwrap().resolve("demo", &path, &variable).unwrap().allow();
        plans.push((plan, Some(std::sync::Arc::new(conn))));
    }
    let refreshed = prepare(plans, &cancel);
    assert_eq!(refreshed.len(), 2);
    for connection in refreshed {
        assert_eq!(connection.unwrap().tools().len(), 2);
    }
}
