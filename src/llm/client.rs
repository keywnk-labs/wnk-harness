//! OpenAI-compatible HTTP + SSE client tailored for vLLM (`/v1/models` and
//! `/v1/chat/completions`).
//!
//! [`StreamParser`] turns SSE lines into text deltas, reasoning (`reasoning_content`
//! or leading `<think>...</think>`), assembled `tool_calls`, and token usage.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read};
use std::time::Duration;

use crate::usage::Tokens;
use crate::util::{Cancel, cut};
use anyhow::{Context, bail, ensure};
use serde_json::{Value, json};

use super::discovery::{self, Metadata};
use super::native::{Messages, Responses};
use super::retry;
pub use crate::llm::images::user_message;
use crate::llm::models::{Protocol, ResolvedModel};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a server gets to start answering: it reads the whole
/// conversation first, which a slow one takes minutes for.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long one answer may take in all if the turn is not stopped.
const STREAM_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Tokens left free between what is asked for and the end of the window:
/// what a conversation holds is only known roughly before it is sent.
pub(crate) const WINDOW_MARGIN: u64 = 64;
/// The fewest tokens an answer is asked for.
pub(crate) const MIN_ANSWER: u64 = 256;
const ERROR_BODY_MAX: usize = 800;

/// Transport abstraction so the multi-step agent loop can run over real HTTP
/// ([`HttpTransport`]) or a deterministic in-memory SSE transport in tests.
pub trait Transport: Send + Sync {
    fn probe_models(
        &self,
        base_url: &str,
        api_key: Option<&str>,
        headers: &[(String, String)],
    ) -> Result<Vec<Metadata>, String>;

    fn stream_chat(
        &self,
        model: &ResolvedModel,
        body: &ChatBody<'_>,
        step: usize,
        cancel: &Cancel,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> anyhow::Result<StepResponse>;
}

/// Default HTTP + SSE transport backed by `ureq`.
pub struct HttpTransport;

impl Transport for HttpTransport {
    fn probe_models(
        &self,
        base_url: &str,
        api_key: Option<&str>,
        headers: &[(String, String)],
    ) -> Result<Vec<Metadata>, String> {
        probe_models(base_url, api_key, headers)
    }

    fn stream_chat(
        &self,
        model: &ResolvedModel,
        body: &ChatBody<'_>,
        step: usize,
        cancel: &Cancel,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> anyhow::Result<StepResponse> {
        stream_chat(model, body, step, cancel, on_delta)
    }
}

fn http_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        // Read errors from the model server, including the actual window limit.
        .http_status_as_error(false)
        // Shutdown interrupts socket I/O, but not DNS or a pending TCP connect.
        .timeout_resolve(Some(CONNECT_TIMEOUT))
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_recv_response(Some(ANSWER_TIMEOUT))
        .timeout_recv_body(Some(STREAM_TIMEOUT))
        .build();
    ureq::Agent::new_with_config(config)
}

/// Probe `GET {base_url}/models` and return the model limits and IDs the server reports.
/// Takes an [`Endpoint`](crate::llm::models::Endpoint) as it is: no trailing `/`, no empty key.
pub fn probe_models(
    base_url: &str,
    api_key: Option<&str>,
    headers: &[(String, String)],
) -> Result<Vec<Metadata>, String> {
    let data = get_catalog(&format!("{base_url}/models"), api_key, headers)?;
    let ollama = base_url.contains(":11434/")
        || data["data"].as_array().is_some_and(|items| items.iter().any(|item| item["owned_by"] == "ollama"));
    let running = if ollama {
        let root = base_url.strip_suffix("/v1").unwrap_or(base_url);
        get_catalog(&format!("{root}/api/ps"), api_key, headers).ok()
    } else {
        None
    };
    Ok(discovery::parse(&data, running.as_ref()))
}

fn get_catalog(url: &str, api_key: Option<&str>, headers: &[(String, String)]) -> Result<Value, String> {
    // A probe shares one deadline across retries, including Retry-After.
    let end = std::time::Instant::now() + PROBE_TIMEOUT;
    let config = ureq::Agent::config_builder().http_status_as_error(false).build();
    let agent = ureq::Agent::new_with_config(config);
    retry::until(&Cancel::new(), Some(end), || {
        let left = end.checked_duration_since(std::time::Instant::now()).context("Model probe timed out")?;
        let mut req = agent.get(url).config().timeout_global(Some(left)).build();
        if let Some(key) = api_key {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }
        for (name, value) in headers {
            req = req.header(name, value);
        }
        let mut response = req.call().map_err(|error| anyhow::anyhow!("{url}: {error}"))?;
        let status = response.status().as_u16();
        let body = response.body_mut().read_to_string().unwrap_or_default();
        if !(200..300).contains(&status) {
            let after = response.headers().get("Retry-After").and_then(|v| v.to_str().ok());
            return Err(retry::http(status, format_http_error(url, status, &body), after));
        }
        serde_json::from_str(&body).map_err(|_| anyhow::anyhow!("{url}: invalid JSON"))
    })
    .map_err(|error| error.to_string())
}

/// Whether `error` is a server saying that what it was sent, with the
/// answer that was asked for, is more than the window of its model takes.
pub(crate) fn window_exceeded(error: &anyhow::Error) -> bool {
    let said = format!("{error:#}").to_lowercase();
    said.contains("maximum context length")
        || said.contains("context_length_exceeded")
        || said.contains("context window")
}

/// Build the JSON payload for `POST {base_url}/chat/completions`, merging
/// `extra_body` and clamping `max_tokens` so `prompt + max_tokens` cannot
/// exceed `context_window` on strict vLLM servers. `held` is how many
/// tokens `messages` come to, as far as it is known: the more of what the
/// server last counted and what they look like.
pub fn build_chat_body<'a>(model: &ResolvedModel, messages: &'a [Value], tools: &'a Value, held: u64) -> ChatBody<'a> {
    let mut map = serde_json::Map::new();
    for (k, v) in &model.extra_body {
        map.insert(k.clone(), v.clone());
    }
    map.remove("messages");
    map.remove("tools");
    map.insert("model".into(), json!(model.id));
    let tools = tools.as_array().is_some_and(|list| !list.is_empty()).then_some(tools);
    if tools.is_some() {
        map.insert("tool_choice".into(), json!("auto"));
    } else {
        map.remove("tool_choice");
    }
    // Apply window retries to both ways of setting the limit. Otherwise an extra_body
    // value would keep the same rejected request in the loop indefinitely.
    let configured = model
        .max_tokens
        .map(u64::from)
        .or_else(|| map.get("max_tokens")?.as_u64())
        .or_else(|| map.get("max_output_tokens")?.as_u64());
    if let Some(configured_max) = configured {
        let room = model.context_window.saturating_sub(held).saturating_sub(WINDOW_MARGIN);
        map.insert("max_tokens".into(), json!(configured_max.min(room.max(MIN_ANSWER))));
    }
    map.insert("stream".into(), json!(true));
    map.insert("stream_options".into(), json!({ "include_usage": true }));
    ChatBody { fields: map, messages, tools }
}

/// One `/chat/completions` request. The messages and the tools are borrowed, so a long
/// conversation and a long list of tools are not copied for every step.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ChatBody<'a> {
    #[serde(flatten)]
    pub fields: serde_json::Map<String, Value>,
    pub messages: &'a [Value],
    /// `None`: the request offers no tool.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<&'a Value>,
}

impl ChatBody<'_> {
    pub fn max_tokens(&self) -> Option<u64> {
        self.fields.get("max_tokens")?.as_u64()
    }

    /// As it is sent, for a test transport to look at.
    pub fn to_value(&self) -> Value {
        json!(self)
    }
}

/// One assembled tool call emitted at the end of a streamed assistant turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// Incremental event produced while reading one SSE completion stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamDelta {
    Text(String),
    Thinking(String),
}

/// Final outcome of one `/chat/completions` streaming call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StepResponse {
    pub text: String,
    /// Provider reasoning to echo only in subsequent steps of the same turn.
    pub reasoning_content: Option<String>,
    /// Signed or encrypted provider blocks, replayed within the current turn only.
    pub reasoning_items: Vec<Value>,
    pub tool_calls: Vec<AssembledToolCall>,
    /// What the server counted. Its total is the conversation so far with this answer.
    pub tokens: Tokens,
    /// The answer ends where the tokens it may take ran out
    /// (`finish_reason: "length"`), not where the model was done.
    pub cut_off: bool,
}

impl StepResponse {
    /// Convert the assistant's reply into the exact OpenAI `assistant`
    /// message object to append to the thread JSONL.
    pub fn assistant_message(&self) -> Value {
        let mut msg = serde_json::Map::new();
        msg.insert("role".into(), json!("assistant"));
        if self.tool_calls.is_empty() {
            msg.insert("content".into(), json!(self.text));
        } else {
            if self.text.is_empty() {
                msg.insert("content".into(), Value::Null);
            } else {
                msg.insert("content".into(), json!(self.text));
            }
            let calls: Vec<Value> = self
                .tool_calls
                .iter()
                .map(|call| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": {
                            "name": call.name,
                            "arguments": call.arguments,
                        }
                    })
                })
                .collect();
            msg.insert("tool_calls".into(), Value::Array(calls));
        }
        Value::Object(msg)
    }
}

/// Stream one completion step from `model`, invoking `on_delta` as text and
/// reasoning chunks arrive, and stopping immediately if `cancel` is triggered.
pub fn stream_chat(
    model: &ResolvedModel,
    body: &ChatBody<'_>,
    step: usize,
    cancel: &Cancel,
    mut on_delta: impl FnMut(StreamDelta),
) -> anyhow::Result<StepResponse> {
    let endpoint = match model.protocol {
        Protocol::ChatCompletions => "chat/completions",
        Protocol::Anthropic => "messages",
        Protocol::Responses => "responses",
    };
    let url = format!("{}/{endpoint}", model.base_url);
    let agent = cancel.http_agent(http_agent);
    // Cancellation during pool initialization could not yet shut it down.
    check_running(cancel)?;
    let payload = super::wire::encode(model.protocol, body)?;
    retry::request(cancel, || {
        let mut req = agent.post(&url).header("Content-Type", "application/json").header("Accept", "text/event-stream");
        if let Some(key) = &model.api_key {
            req = req.header("Authorization", &format!("Bearer {key}"));
        }
        for (name, value) in &model.headers {
            req = req.header(name, value);
        }
        let mut response = req.send(payload.as_bytes()).map_err(|error| anyhow::anyhow!("{url}: {error}"))?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            let mut raw = String::new();
            let _ = response.body_mut().as_reader().take(16 * 1024).read_to_string(&mut raw);
            return Err(retry::http(
                status,
                format_http_error(&url, status, &raw),
                response.headers().get("Retry-After").and_then(|v| v.to_str().ok()),
            ));
        }

        let reader = BufReader::new(response.into_body().into_reader());
        read_stream(reader, step, cancel, &url, model.protocol, &mut on_delta)
    })
}

pub(super) fn check_running(cancel: &Cancel) -> anyhow::Result<()> {
    ensure!(!cancel.is_cancelled(), tr!("Stopped", "已停止"));
    Ok(())
}

/// Upper bound for one line or one event spanning several lines.
const LINE_MAX: usize = 4 * 1024 * 1024;
/// The most that is read of one answer.
const ANSWER_MAX: usize = 64 * 1024 * 1024;
/// The most tool calls one answer may make.
pub(super) const TOOL_CALLS_MAX: usize = 128;
/// Where an assistant message holds the signed or encrypted reasoning of its answer, for the later
/// requests of the same turn. Only Messages and Responses give any, and their requests are written
/// from it (`wire`). It is never in a transcript.
pub(crate) const REASONING: &str = "_wnk_reasoning";
/// How much of an answer that is no event stream is kept, to see what it says.
const PLAIN_MAX: usize = 1024 * 1024;

/// Read the answer the server at `url` streams.
/// Nothing a server sends is kept without limit, an answer that is one
/// JSON object and no stream is read as what it says, and one that ends
/// before the server said it was over is an error, not the whole answer.
fn read_stream(
    mut reader: impl BufRead,
    step: usize,
    cancel: &Cancel,
    url: &str,
    protocol: Protocol,
    mut on_delta: impl FnMut(StreamDelta),
) -> anyhow::Result<StepResponse> {
    let mut parser = StreamParser::new(step, protocol);
    let (mut line, mut plain, mut read) = (Vec::new(), Vec::new(), 0usize);
    let mut emit = |deltas: Vec<StreamDelta>| -> anyhow::Result<()> {
        for delta in deltas {
            check_running(cancel)?;
            on_delta(delta);
        }
        Ok(())
    };
    let over = loop {
        check_running(cancel)?;
        line.clear();
        let got = (&mut reader)
            .take(LINE_MAX as u64 + 1)
            .read_until(b'\n', &mut line)
            .with_context(|| format!("stream interrupted from {url}"))?;
        check_running(cancel)?;
        read += got;
        if line.len() > LINE_MAX || read > ANSWER_MAX {
            bail!(
                "{url}: the answer is longer than is read ({} MB a line, {} MB in all)",
                LINE_MAX >> 20,
                ANSWER_MAX >> 20
            );
        }
        let text = std::str::from_utf8(&line)
            .context(tr!("Invalid UTF-8 in the model response.", "模型回傳了無效的 UTF-8 資料。"))?;
        let mut deltas = Vec::new();
        // At EOF an empty line also checks for an unfinished multiline event.
        let done = parser.feed_line(text, &mut deltas)?;
        if !parser.saw_data && plain.len() < PLAIN_MAX {
            plain.extend_from_slice(&line);
        }
        emit(deltas)?;
        if done || got == 0 {
            break done;
        }
    };
    if !parser.saw_data {
        // No stream: a server that answers with one object, or says what is wrong with status 200.
        let said: Value = serde_json::from_slice(&plain).unwrap_or(Value::Null);
        let mut deltas = Vec::new();
        parser.decoder.whole(&said, url, &mut deltas)?;
        emit(deltas)?;
    } else if !over && !parser.decoder.finished() {
        bail!("{url}: the server ended the answer early");
    }
    let mut tail = Vec::new();
    let result = parser.finish(&mut tail);
    emit(tail)?;
    check_running(cancel)?;
    Ok(result)
}

fn usage(value: &Value) -> Tokens {
    let input = value["prompt_tokens"].as_u64();
    let output = value["completion_tokens"].as_u64();
    let cached = value["prompt_tokens_details"]["cached_tokens"].as_u64();
    Tokens {
        cache_write: None,
        total: value["total_tokens"].as_u64().or_else(|| input.map(|p| p.saturating_add(output.unwrap_or_default()))),
        input,
        output,
        // Part of the input, whatever a server counts: what reads the counts relies on it.
        cached: cached.map(|hit| input.map_or(hit, |all| hit.min(all))),
    }
}

/// Turn an HTTP error body (such as vLLM's 400 JSON error) into a concise,
/// actionable message.
fn format_http_error(url: &str, status: u16, raw: &str) -> String {
    let extracted = serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|json| {
            json["error"]["message"]
                .as_str()
                .or_else(|| json["message"].as_str())
                .or_else(|| json["detail"].as_str())
                .map(str::to_string)
        })
        .unwrap_or_else(|| cut(raw.trim(), ERROR_BODY_MAX));
    let detail = if extracted.is_empty() { format!("HTTP {status}") } else { format!("HTTP {status}: {extracted}") };
    let lower = detail.to_ascii_lowercase();
    if status == 400 && (lower.contains("enable-auto-tool-choice") || lower.contains("tool-call-parser")) {
        format!(
            "{url} -> {detail}\nHint: start vLLM with `--enable-auto-tool-choice --tool-call-parser <parser>` so OpenAI tool calling is enabled."
        )
    } else {
        format!("{url} -> {detail}")
    }
}

#[derive(Default)]
struct PartialToolCall {
    id: String,
    name: String,
    arguments: String,
}

/// Streaming `<think>...</think>` splitter for models whose vLLM instance was
/// started without `--reasoning-parser`. Only treats `<think>` at the very
/// start of an assistant message as reasoning so `<think>` mentioned later in
/// code blocks is never swallowed.
#[derive(Debug, Default)]
struct ThinkSplitter {
    state: ThinkState,
    buf: String,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum ThinkState {
    #[default]
    Start,
    Inside,
    AfterStripNewline,
    Plain,
}

const OPEN_TAG: &str = "<think>";
const CLOSE_TAG: &str = "</think>";

impl ThinkSplitter {
    fn push(&mut self, chunk: &str, out: &mut Vec<StreamDelta>) {
        if chunk.is_empty() {
            return;
        }
        match self.state {
            ThinkState::Plain => out.push(StreamDelta::Text(chunk.to_string())),
            ThinkState::AfterStripNewline => {
                let rest = chunk.trim_start_matches(['\r', '\n']);
                if !rest.is_empty() {
                    self.state = ThinkState::Plain;
                    out.push(StreamDelta::Text(rest.to_string()));
                } else if !chunk.chars().all(|c| matches!(c, '\r' | '\n')) {
                    self.state = ThinkState::Plain;
                }
            }
            ThinkState::Start => {
                self.buf.push_str(chunk);
                let trimmed_len = self.buf.len() - self.buf.trim_start().len();
                let after_ws = &self.buf[trimmed_len..];
                if after_ws.is_empty() {
                    return;
                }
                if let Some(rest) = after_ws.strip_prefix(OPEN_TAG) {
                    let rest = rest.trim_start_matches(['\r', '\n']).to_string();
                    self.buf.clear();
                    self.state = ThinkState::Inside;
                    self.push(&rest, out);
                } else if OPEN_TAG.starts_with(after_ws) {
                    // Wait for more bytes to know whether `<think>` completes.
                } else {
                    let full = std::mem::take(&mut self.buf);
                    self.state = ThinkState::Plain;
                    out.push(StreamDelta::Text(full));
                }
            }
            ThinkState::Inside => {
                self.buf.push_str(chunk);
                if let Some(end) = self.buf.find(CLOSE_TAG) {
                    let thought = self.buf[..end].to_string();
                    let after = self.buf[end + CLOSE_TAG.len()..].to_string();
                    self.buf.clear();
                    if !thought.is_empty() {
                        out.push(StreamDelta::Thinking(thought));
                    }
                    self.state = ThinkState::AfterStripNewline;
                    self.push(&after, out);
                } else {
                    // Keep up to `CLOSE_TAG.len() - 1` trailing bytes in case `</think>` spans chunks.
                    let safe = safe_prefix_len(&self.buf, CLOSE_TAG.len() - 1);
                    if safe > 0 {
                        let emit = self.buf[..safe].to_string();
                        self.buf.drain(..safe);
                        out.push(StreamDelta::Thinking(emit));
                    }
                }
            }
        }
    }

    fn finish(&mut self, out: &mut Vec<StreamDelta>) {
        if self.buf.is_empty() {
            return;
        }
        let leftover = std::mem::take(&mut self.buf);
        match self.state {
            ThinkState::Inside => out.push(StreamDelta::Thinking(leftover)),
            _ => out.push(StreamDelta::Text(leftover)),
        }
        self.state = ThinkState::Plain;
    }
}

fn safe_prefix_len(text: &str, hold_bytes: usize) -> usize {
    if text.len() <= hold_bytes {
        return 0;
    }
    let mut cut = text.len() - hold_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    cut
}

/// An error of Chat Completions. A server gives its status as the number in `code`, or names
/// the kind of error in `type`.
fn chat_error(error: &Value, started: bool) -> anyhow::Error {
    let code = &error["code"];
    let number = code.as_u64().or_else(|| code.as_str()?.parse().ok()).and_then(|n| u16::try_from(n).ok());
    let status = number.or(match error["type"].as_str().or(code.as_str()) {
        Some("rate_limit_error" | "rate_limit_exceeded") => Some(429),
        Some("server_error") => Some(503),
        _ => None,
    });
    retry::event(error, status, started)
}

fn malformed() -> &'static str {
    tr!("Invalid event in the model response. The reply is incomplete.", "模型回傳的串流事件損毀，回覆不完整。")
}

/// The lines of an event stream, put together into the events of an answer. What an event says
/// is for the decoder of the server's protocol.
pub struct StreamParser {
    /// An event that goes on in the next line.
    partial: String,
    /// An event was read: it is a stream.
    saw_data: bool,
    decoder: Decoder,
}

/// What reads the events of each protocol.
enum Decoder {
    Chat(Chat),
    Messages(Messages),
    Responses(Responses),
}

impl Decoder {
    /// One event. `true`: it ended the answer.
    fn feed(&mut self, event: &Value, out: &mut Vec<StreamDelta>) -> anyhow::Result<bool> {
        match self {
            Self::Chat(chat) => chat.feed(event, out).map(|()| false),
            Self::Messages(messages) => messages.feed(event, out),
            Self::Responses(responses) => responses.feed(event, out),
        }
    }

    /// An answer that came as one object and not as a stream, from `url`.
    fn whole(&mut self, said: &Value, url: &str, out: &mut Vec<StreamDelta>) -> anyhow::Result<()> {
        let complete = match self {
            Self::Chat(chat) => {
                if said["error"].is_object() {
                    return Err(chat_error(&said["error"], false).context(url.to_string()));
                }
                let Some(choice) = said["choices"].get(0).filter(|choice| choice["message"].is_object()) else {
                    bail!("{url}: the server answered with nothing that can be read");
                };
                let whole = json!({
                    "choices": [{"delta": choice["message"], "finish_reason": choice["finish_reason"]}],
                    "usage": said["usage"],
                });
                return chat.feed(&whole, out);
            }
            Self::Messages(messages) => messages.feed(said, out)?,
            Self::Responses(responses) => responses.feed(said, out)?,
        };
        ensure!(complete, "Incomplete response");
        Ok(())
    }

    /// The server said that the answer was over, in a stream that it then only closed.
    fn finished(&self) -> bool {
        matches!(self, Self::Chat(chat) if chat.finished)
    }

    fn finish(self, out: &mut Vec<StreamDelta>) -> StepResponse {
        match self {
            Self::Chat(chat) => chat.finish(out),
            Self::Messages(messages) => messages.finish(),
            Self::Responses(responses) => responses.finish(),
        }
    }
}

/// OpenAI `/v1/chat/completions`.
struct Chat {
    step: usize,
    text: String,
    splitter: ThinkSplitter,
    reasoning_content: Option<String>,
    tools: BTreeMap<usize, PartialToolCall>,
    tokens: Tokens,
    cut_off: bool,
    /// Something of the answer arrived: a request that is refused now is not sent again.
    started: bool,
    /// The server said the answer was over (`finish_reason`).
    finished: bool,
}

impl StreamParser {
    pub fn new(step: usize, protocol: Protocol) -> Self {
        let decoder = match protocol {
            Protocol::ChatCompletions => Decoder::Chat(Chat {
                step,
                text: String::new(),
                splitter: ThinkSplitter::default(),
                reasoning_content: None,
                tools: BTreeMap::new(),
                tokens: Tokens::default(),
                cut_off: false,
                started: false,
                finished: false,
            }),
            Protocol::Anthropic => Decoder::Messages(Messages::default()),
            Protocol::Responses => Decoder::Responses(Responses::default()),
        };
        Self { partial: String::new(), saw_data: false, decoder }
    }

    /// Feed one raw line from the HTTP stream. Returns `Ok(true)` when the answer is over.
    pub fn feed_line(&mut self, line: &str, out: &mut Vec<StreamDelta>) -> anyhow::Result<bool> {
        let trimmed = line.trim();
        let malformed = malformed();
        // Some servers send adjacent complete JSON lines without blank separators.
        // Only buffer an incomplete object, then join its data fields until a blank line.
        let parsed = if trimmed.is_empty() && !self.partial.is_empty() {
            serde_json::from_str(&std::mem::take(&mut self.partial))
        } else {
            let Some(data) = trimmed.strip_prefix("data:").map(str::trim).filter(|s| !s.is_empty()) else {
                return Ok(false);
            };
            self.saw_data = true;
            if data == "[DONE]" {
                // Only Chat Completions ends a stream with this line.
                ensure!(self.partial.is_empty() && matches!(self.decoder, Decoder::Chat(_)), malformed);
                return Ok(true);
            }
            if !self.partial.is_empty() {
                ensure!(self.partial.len() + 1 + data.len() <= LINE_MAX, malformed);
                self.partial.push('\n');
                self.partial.push_str(data);
                return Ok(false);
            }
            let parsed = serde_json::from_str(data);
            if parsed.as_ref().is_err_and(serde_json::Error::is_eof) {
                self.partial.push_str(data);
                return Ok(false);
            }
            parsed
        };
        let event: Value = parsed.context(malformed)?;
        ensure!(event.is_object(), malformed);
        self.decoder.feed(&event, out)
    }

    pub fn finish(self, out: &mut Vec<StreamDelta>) -> StepResponse {
        self.decoder.finish(out)
    }
}

impl Chat {
    fn feed(&mut self, chunk: &Value, out: &mut Vec<StreamDelta>) -> anyhow::Result<()> {
        let malformed = malformed();
        if chunk.get("error").is_some_and(|e| !e.is_null()) {
            return Err(chat_error(&chunk["error"], self.started));
        }
        if let Some(value) = chunk.get("usage").filter(|u| u.is_object()) {
            let tokens = usage(value);
            if tokens != Tokens::default() {
                self.tokens = tokens;
                self.started = true;
            }
        }
        let Some(choices) = chunk["choices"].as_array() else {
            ensure!(chunk["choices"].is_null(), malformed);
            return Ok(());
        };
        let Some(first) = choices.first() else {
            return Ok(());
        };
        ensure!(first.is_object(), malformed);
        if let Some(reason) = first["finish_reason"].as_str() {
            (self.finished, self.cut_off) = (true, self.cut_off || reason == "length");
        }
        let delta = &first["delta"];
        ensure!(delta.is_null() || delta.is_object(), malformed);

        self.started |=
            ["content", "reasoning_content", "reasoning", "tool_calls"].iter().any(|key| !delta[key].is_null());
        if let Some(piece) = delta["reasoning_content"].as_str() {
            self.reasoning_content.get_or_insert_default().push_str(piece);
        }
        if let Some(reasoning) =
            delta["reasoning_content"].as_str().or_else(|| delta["reasoning"].as_str()).filter(|s| !s.is_empty())
        {
            out.push(StreamDelta::Thinking(reasoning.to_string()));
        }

        if let Some(content) = delta["content"].as_str().filter(|s| !s.is_empty()) {
            let start_ix = out.len();
            self.splitter.push(content, out);
            for emitted in &out[start_ix..] {
                if let StreamDelta::Text(piece) = emitted {
                    self.text.push_str(piece);
                }
            }
        }

        if !delta["tool_calls"].is_null() {
            let calls = delta["tool_calls"].as_array().context(malformed)?;
            for (pos, call) in calls.iter().enumerate() {
                ensure!(call.is_object(), malformed);
                let function = &call["function"];
                ensure!(function.is_null() || function.is_object(), malformed);
                ensure!(function["name"].is_null() || function["name"].is_string(), malformed);
                // An invalid index must not attach these arguments to another call.
                ensure!(call["index"].is_null() || call["index"].is_u64(), malformed);
                let index = call["index"].as_u64().map_or(pos, |n| n as usize);
                if self.tools.len() >= TOOL_CALLS_MAX && !self.tools.contains_key(&index) {
                    bail!("the answer makes more than {TOOL_CALLS_MAX} tool calls");
                }
                let entry = self.tools.entry(index).or_default();
                if let Some(id) = call["id"].as_str().filter(|s| !s.is_empty()) {
                    entry.id = id.to_string();
                }
                if let Some(name) = function["name"].as_str().filter(|s| !s.is_empty()) {
                    entry.name.push_str(name);
                }
                if !function["arguments"].is_null() {
                    entry.arguments.push_str(function["arguments"].as_str().context(malformed)?);
                }
            }
        }
        Ok(())
    }

    fn finish(mut self, out: &mut Vec<StreamDelta>) -> StepResponse {
        let start_ix = out.len();
        self.splitter.finish(out);
        for emitted in &out[start_ix..] {
            if let StreamDelta::Text(piece) = emitted {
                self.text.push_str(piece);
            }
        }
        let step = self.step;
        let tool_calls = self
            .tools
            .into_iter()
            .filter(|(_, call)| !call.name.trim().is_empty())
            .map(|(ix, call)| AssembledToolCall {
                id: if call.id.is_empty() { format!("call_{step}_{ix}") } else { call.id },
                name: call.name,
                arguments: if call.arguments.trim().is_empty() { "{}".to_string() } else { call.arguments },
            })
            .collect();
        StepResponse {
            text: self.text,
            reasoning_content: self.reasoning_content,
            reasoning_items: Vec::new(),
            tool_calls,
            tokens: self.tokens,
            cut_off: self.cut_off,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_rejections_only_before_the_first_delta() {
        let mut n = 0;
        let reply = retry::request(&Cancel::new(), || {
            n += 1;
            match n {
                1 => Err(retry::http(503, "unavailable".into(), None)),
                2 => stream("data: {\"error\":{\"code\":429,\"message\":\"busy\"}}\n"),
                _ => stream("data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\ndata: [DONE]\n"),
            }
        })
        .unwrap();
        assert_eq!((reply.text.as_str(), n), ("ok", 3));
        for delta in
            [json!({"content":"shown"}), json!({"tool_calls":[{"index":0}]}), json!({"reasoning_content":"plan"})]
        {
            let mut n = 0;
            let result = retry::request(&Cancel::new(), || {
                n += 1;
                stream(&format!(
                    "data: {}\ndata: {{\"error\":{{\"status\":503}}}}\n",
                    json!({"choices":[{"delta":delta}]})
                ))
            });
            assert!(result.is_err());
            assert_eq!(n, 1);
        }
    }

    #[test]
    fn each_protocol_says_which_of_its_errors_may_pass() {
        let events = |list: &[Value]| list.iter().map(|event| format!("data: {event}\n\n")).collect::<String>();
        let read = |protocol, body: String| {
            read_stream(std::io::Cursor::new(body.into_bytes()), 1, &Cancel::default(), "http://x", protocol, |_| {})
        };
        let messages = events(&[
            json!({"type":"message_start","message":{"usage":{}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"ok"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_stop"}),
        ]);
        let responses = events(&[
            json!({"type":"response.output_text.delta","delta":"ok"}),
            json!({"type":"response.completed","response":{"usage":{},
                "output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}]}}),
        ]);
        for (protocol, busy, wrong, answer) in [
            (
                Protocol::Anthropic,
                json!({"type":"error","error":{"type":"overloaded_error","message":"busy"}}),
                json!({"type":"error","error":{"type":"invalid_request_error","message":"wrong"}}),
                messages,
            ),
            (
                Protocol::Responses,
                json!({"type":"error","code":"rate_limit_exceeded","message":"busy"}),
                json!({"type":"response.failed","response":{"error":{"code":"invalid_prompt","message":"wrong"}}}),
                responses,
            ),
        ] {
            let mut n = 0;
            let reply = retry::request(&Cancel::new(), || {
                n += 1;
                read(protocol, if n == 1 { events(std::slice::from_ref(&busy)) } else { answer.clone() })
            });
            assert_eq!((reply.unwrap().text.as_str(), n), ("ok", 2));
            let mut n = 0;
            let refused = retry::request(&Cancel::new(), || {
                n += 1;
                read(protocol, events(std::slice::from_ref(&wrong)))
            });
            assert_eq!((refused.unwrap_err().to_string().as_str(), n), ("wrong", 1));
        }
    }

    fn stream(body: &str) -> anyhow::Result<StepResponse> {
        read_stream(
            std::io::Cursor::new(body.as_bytes().to_vec()),
            1,
            &Cancel::default(),
            "http://x",
            Protocol::ChatCompletions,
            |_| {},
        )
    }

    #[test]
    fn stopping_during_a_read_discards_the_line_that_arrives() {
        struct Late(Cancel);
        impl Read for Late {
            fn read(&mut self, dest: &mut [u8]) -> std::io::Result<usize> {
                self.0.cancel();
                let mut line = b"data: {\"choices\":[{\"delta\":{\"content\":\"late\"}}]}\n".as_slice();
                line.read(dest)
            }
        }
        let cancel = Cancel::new();
        let reader = BufReader::new(Late(cancel.clone()));
        assert!(
            read_stream(reader, 1, &cancel, "http://x", Protocol::ChatCompletions, |_| panic!("late event")).is_err()
        );
    }

    #[test]
    fn cancellation_suppresses_the_rest_of_a_buffered_event_and_the_final_flush() {
        for content in ["answer", "<thi"] {
            let delta = json!({"reasoning_content": "plan", "content":content});
            let body = format!("data: {}\n\ndata: [DONE]\n", json!({"choices":[{"delta":delta}]}));
            let cancel = Cancel::new();
            let mut seen = Vec::new();
            let result = read_stream(body.as_bytes(), 1, &cancel, "http://x", Protocol::ChatCompletions, |delta| {
                seen.push(delta);
                cancel.cancel();
            });
            assert!(result.is_err());
            assert_eq!(seen, [StreamDelta::Thinking("plan".into())]);
        }
    }

    #[test]
    fn multiline_events_allow_comments_keepalives_and_usage() {
        let body = concat!(
            ": keepalive\r\n\r\nevent: message\r\ndata:\r\n",
            "data: {\"choices\": [\r\n",
            "id: 1\r\n: ping\r\n",
            "data: {\"delta\": {\"content\":\"Hi\"}}\r\n",
            "data: ]}\r\n\r\n",
            "data: {\"choices\":[], \"usage\":{\"total_tokens\":42}}\n",
            "data: [DONE]\n"
        );
        let answer = stream(body).unwrap();
        assert_eq!(answer.text, "Hi");
        assert_eq!(answer.tokens.total, Some(42));
    }

    #[test]
    fn a_damaged_event_cannot_be_skipped_even_when_the_server_reports_success() {
        let said = "data: {\"choices\":[{\"delta\":{\"content\":\"before\"}}]}\n\n";
        let over = "data: {\"choices\":[{\"delta\":{\"content\":\"after\"},\"finish_reason\":\"stop\"}]}\n\n";
        for damaged in [
            "{broken",
            "{\"choices\":",
            "null",
            r#"{"choices":[{"delta":{"tool_calls":[{"function":{"arguments":5}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":-1,"function":{"arguments":"{}"}}]}}]}"#,
        ] {
            assert!(stream(&format!("{said}data: {damaged}\n\n{over}data: [DONE]\n")).is_err());
        }
        assert!(stream(&format!("{over}data: {{")).is_err());
        assert!(stream(&format!("{over}data: {{\ndata: [DONE]\n")).is_err());
        let invalid = b"data: {\"choices\":[{\"delta\":{\"content\":\"\xff\"}}]}\n\ndata: [DONE]\n";
        assert!(
            read_stream(invalid.as_slice(), 1, &Cancel::default(), "http://x", Protocol::ChatCompletions, |_| {})
                .is_err()
        );
    }

    #[test]
    fn an_answer_is_read_whole_or_not_at_all() {
        let said = "data: {\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}\n\n";
        let over = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
        assert_eq!(stream(&format!("{said}{over}")).unwrap().text, "Hi");
        assert_eq!(stream(&format!("{said}data: [DONE]\n")).unwrap().text, "Hi");
        // One that just stops is not the whole answer.
        assert!(format!("{:#}", stream(said).unwrap_err()).contains("early"));
        assert!(stream("").is_err());

        // No stream, but one object: what it says, or what it says is wrong.
        let whole = r#"{"choices":[{"message":{"role":"assistant","content":"All of it",
            "tool_calls":[{"id":"c1","function":{"name":"read","arguments":"{}"}}]},"finish_reason":"stop"}]}"#;
        let answer = stream(whole).unwrap();
        assert_eq!((answer.text.as_str(), answer.tool_calls[0].name.as_str()), ("All of it", "read"));
        let wrong = stream(r#"{"error":{"message":"model not found"}}"#).unwrap_err();
        assert!(format!("{wrong:#}").contains("model not found"));
        assert!(stream("<html>busy</html>").is_err());

        // A line without end is not read to its end, and neither are calls without number.
        let endless = format!("data: {}", "x".repeat(LINE_MAX + 10));
        assert!(format!("{:#}", stream(&endless).unwrap_err()).contains("longer"));
        let calls: String = (0..=TOOL_CALLS_MAX)
            .map(|at| {
                let call = json!({"index": at, "function": {"name": "read"}});
                format!("data: {}\n", json!({"choices": [{"delta": {"tool_calls": [call]}}]}))
            })
            .collect();
        assert!(format!("{:#}", stream(&calls).unwrap_err()).contains("tool calls"));
    }

    #[test]
    fn parses_split_think_tags_reasoning_content_tool_calls_and_usage() {
        let mut parser = StreamParser::new(1, Protocol::ChatCompletions);
        let mut deltas = Vec::new();
        let lines = [
            r#"data: {"choices":[{"delta":{"content":"<thi"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"nk>\nplan first</th"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"ink>\nHello "}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"<think>kept in code</think>"}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_abc","function":{"name":"read","arguments":"{\"pa"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a.rs\"}"}}]}}]}"#,
            r#"data: {"choices":[],"usage":{"prompt_tokens":1200,"prompt_tokens_details":{"cached_tokens":1024},"completion_tokens":80,"total_tokens":1280}}"#,
            "data: [DONE]",
        ];
        for line in lines {
            if parser.feed_line(line, &mut deltas).unwrap() {
                break;
            }
        }
        let finished = parser.finish(&mut deltas);
        let thought: String = deltas
            .iter()
            .filter_map(|d| match d {
                StreamDelta::Thinking(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(thought, "plan first");
        // Subsequent `<think>` inside the answer body is preserved literally.
        assert_eq!(finished.text, "Hello <think>kept in code</think>");
        assert_eq!(
            finished.tool_calls,
            vec![AssembledToolCall {
                id: "call_abc".into(),
                name: "read".into(),
                arguments: "{\"path\":\"a.rs\"}".into()
            }]
        );
        let counted =
            Tokens { cache_write: None, total: Some(1280), input: Some(1200), output: Some(80), cached: Some(1024) };
        assert_eq!(finished.tokens, counted);
        let more_than_all = json!({"prompt_tokens": 10, "prompt_tokens_details": {"cached_tokens": 25}});
        assert_eq!(usage(&more_than_all).cached, Some(10));
        assert!(!finished.cut_off);

        // An answer that ran out of tokens says so.
        let mut parser = StreamParser::new(1, Protocol::ChatCompletions);
        let line = r#"data: {"choices":[{"delta":{"content":"half an ans"},"finish_reason":"length"}]}"#;
        parser.feed_line(line, &mut deltas).unwrap();
        assert!(parser.finish(&mut deltas).cut_off);
    }

    #[test]
    fn clamps_max_tokens_to_remaining_context_window_and_merges_extra_body() {
        let mut extra_body = BTreeMap::new();
        extra_body.insert("top_k".into(), json!(20));
        extra_body.insert("chat_template_kwargs".into(), json!({"enable_thinking": true}));
        let model = ResolvedModel {
            protocol: Default::default(),
            key: "vllm/qwen".into(),
            id: "Qwen/Qwen3".into(),
            base_url: "http://localhost:8000/v1".into(),
            api_key: None,
            headers: Vec::new(),
            context_window: 16_384,
            max_tokens: Some(8_192),
            vision: false,
            price: None,
            extra_body,
        };
        let message = [json!({"role": "user", "content": "hi"})];
        let body = build_chat_body(&model, &message, &json!([]), 14_000).to_value();
        assert_eq!(body["messages"][0]["content"], "hi");
        assert_eq!(body["top_k"], 20);
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);
        // 16384 - 14000 - 64 = 2320, avoiding vLLM's 400 max_tokens overflow.
        assert_eq!(body["max_tokens"], 2_320);
        assert!(body.get("tools").is_none());
        // With room for all of it, all of it is asked for; with none, the least.
        assert_eq!(build_chat_body(&model, &message, &json!([]), 500).max_tokens(), Some(8_192));
        assert_eq!(build_chat_body(&model, &message, &json!([]), 16_300).max_tokens(), Some(256));
        let mut extra = ResolvedModel { max_tokens: None, ..model };
        extra.extra_body.insert("max_tokens".into(), json!(8192));
        extra.extra_body.insert("tools".into(), json!([{}]));
        let follow_up = build_chat_body(&extra, &message, &Value::Null, 14_000).to_value();
        assert_eq!(follow_up["max_tokens"], 2320);
        assert!(follow_up.get("tools").is_none());
    }
}
