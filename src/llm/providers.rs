//! Exercise the real HTTP transport using a local, scripted model server.
use super::models::Protocol;
use crate::{Engine, Event, Request};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::Duration;

fn sse(events: &[Value]) -> String {
    events.iter().map(|v| format!("event: message\ndata: {v}\n\n")).collect()
}

fn responses() -> [String; 2] {
    let call = json!({"type":"function_call","name":"list","call_id":"act1","arguments":""});
    let usage =
        json!({"input_tokens":16,"input_tokens_details":{"cached_tokens":4},"output_tokens":5,"total_tokens":21});
    [
        sse(&[
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","encrypted_content":"opaque","summary":[]}}),
            json!({"type":"response.output_item.added","output_index":1,"item":call}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{"}),
            json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"}"}),
            json!({"type":"response.completed","response":{"usage":usage}}),
        ]),
        sse(&[
            json!({"type":"response.output_text.delta","delta":"OK"}),
            json!({"type":"response.completed","response":{"output":[{"type":"message","content":[{"type":"output_text","text":"OK"}]}],"usage":usage}}),
        ]),
    ]
}

fn messages() -> [String; 2] {
    let usage =
        json!({"input_tokens":10,"cache_read_input_tokens":4,"cache_creation_input_tokens":2,"output_tokens":5});
    [
        sse(&[
            json!({"type":"message_start","message":{"usage":usage}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"internal"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"opaque"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","name":"list","id":"act1","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
            json!({"type":"content_block_stop","index":1}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}),
            json!({"type":"message_stop"}),
        ]),
        json!({"type":"message","content":[{"type":"text","text":"OK"}],"usage":usage}).to_string(),
    ]
}

fn exercise(protocol: Protocol) {
    let anthropic = protocol == Protocol::Anthropic;
    let name = if anthropic { "anthropic" } else { "responses" };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let [first, second] = if anthropic { messages() } else { responses() };
        let mut posts = Vec::new();
        for (status, body) in [
            (503, "unavailable".into()),
            (200, json!({"data":[{"id":"demo"}]}).to_string()),
            (429, "busy".into()),
            (200, first),
            (200, second),
        ] {
            let (mut tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(Duration::from_secs(8))).unwrap();
            let mut reader = BufReader::new(&tcp);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut headers).unwrap() > 0)
            }
            let headers = headers.to_lowercase();
            if headers.starts_with("post") {
                let len = headers.lines().find_map(|s| s.strip_prefix("content-length: ")).unwrap().parse().unwrap();
                let mut buf = vec![0; len];
                reader.read_exact(&mut buf).unwrap();
                posts.push((headers, serde_json::from_slice::<Value>(&buf).unwrap()));
            }
            write!(tcp, "HTTP/1.1 {status} test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                .unwrap();
        }
        posts
    });
    let tmp = crate::test_temp::case();
    let file = tmp.path().join("models.toml");
    std::fs::write(&file,format!("[providers.local]\nprotocol='{name}'\nbase_url='http://{addr}/v1'\nprompt_caching={anthropic}\napi_key='test-key'\n[[providers.local.models]]\nid='demo'\nmax_tokens=1000\nprice={{input=10,cached=2,cache_write=15,output=20}}\n")).unwrap();
    let engine = Engine::in_folder(tmp.path());
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = engine.start(
        Request { workspace: Some(tmp.path().to_owned()), prompt: "inspect".into(), ..Default::default() },
        Box::new(move |e| drop(tx.send(e))),
    );
    let mut session = String::new();
    let mut costs = Vec::new();
    let mut answer = String::new();
    loop {
        match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
            Event::Started { session: id, .. } => session = id,
            Event::Text(piece) => answer.push_str(&piece),
            Event::NeedsApproval(ask) => handle.answer(&ask.id, true),
            Event::Usage(u) => {
                assert_eq!((u.tokens.total, u.tokens.cached), (Some(21), Some(4)));
                costs.push(u.tokens.cost(u.price.unwrap()).unwrap())
            }
            Event::Done { .. } => break,
            Event::Failed(e) => panic!("{e}"),
            _ => {}
        }
    }
    assert_eq!(answer, "OK");
    assert_eq!(costs, vec![if anthropic { 238 } else { 228 }; 2]);
    let history = engine.threads().load(&session).unwrap();
    assert!(!json!(history).to_string().contains("opaque"));
    let posts = server.join().unwrap();
    assert_eq!(posts[0].1, posts[1].1);
    let (headers, request) = &posts[2];
    assert!(request["stream_options"].is_null());
    assert!(request.to_string().contains("opaque"));
    if anthropic {
        assert!(
            headers.starts_with("post /v1/messages ")
                && headers.contains("x-api-key: test-key")
                && headers.contains("anthropic-version: 2023-06-01")
        );
        assert_eq!(request["cache_control"]["type"], "ephemeral");
        assert!(request["tools"][0]["input_schema"].is_object());
        assert_eq!(request["messages"][2]["content"][0]["tool_use_id"], "act1");
    } else {
        assert!(headers.starts_with("post /v1/responses ") && headers.contains("authorization: bearer test-key"));
        assert_eq!(request["store"], false);
        assert_eq!(request["input"][4]["type"], "function_call_output");
        assert_eq!(request["input"][4]["call_id"], "act1");
        assert_eq!(request["max_output_tokens"], 1000);
    }
}

#[test]
fn messages_cache_usage_signed_blocks_and_tool_results() {
    exercise(Protocol::Anthropic)
}
#[test]
fn responses_stream_calls_continue_with_encrypted_reasoning() {
    exercise(Protocol::Responses)
}
