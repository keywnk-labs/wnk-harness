//! The decoders of Anthropic Messages and OpenAI Responses, for an answer that streams and for
//! one that comes whole. What they give is the reply of every protocol: text, calls, accounting
//! and transient reasoning.
use super::{
    client::{AssembledToolCall, StepResponse, StreamDelta, TOOL_CALLS_MAX},
    retry,
};
use crate::usage::Tokens;
use anyhow::{Context, bail, ensure};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Default)]
struct Block {
    item: Value,
    args: String,
    thinking: String,
    signature: String,
}

/// What both decoders gather: the reply so far, and the blocks of it that are still open.
#[derive(Default)]
struct Answer {
    reply: StepResponse,
    blocks: BTreeMap<u64, Block>,
    /// Something of the answer arrived: a request that is refused now is not sent again.
    started: bool,
}

impl Answer {
    fn text(&mut self, s: &str, out: &mut Vec<StreamDelta>) {
        if !s.is_empty() {
            self.started = true;
            self.reply.text.push_str(s);
            out.push(StreamDelta::Text(s.into()));
        }
    }

    /// The call that `item` holds, with its id under the key `id`.
    fn call(&mut self, item: &Value, id: &str, args: String) -> anyhow::Result<()> {
        ensure!(self.reply.tool_calls.len() < TOOL_CALLS_MAX, "Too many tool calls");
        let name = item["name"].as_str().filter(|s| !s.is_empty()).context("Missing tool name")?;
        let id = item[id].as_str().filter(|s| !s.is_empty()).context("Missing tool call id")?;
        self.reply.tool_calls.push(AssembledToolCall { id: id.into(), name: name.into(), arguments: args });
        Ok(())
    }
}

/// Anthropic Messages.
#[derive(Default)]
pub(super) struct Messages {
    answer: Answer,
    /// `message_start` was read.
    message: bool,
}

impl Messages {
    /// One event of the stream, or the whole message. `true`: the answer is complete.
    pub fn feed(&mut self, v: &Value, out: &mut Vec<StreamDelta>) -> anyhow::Result<bool> {
        let kind = v["type"].as_str().unwrap_or("");
        if kind == "error" || !v["error"].is_null() {
            let error = &v["error"];
            // The kinds of error that Messages says may pass.
            let status = match error["type"].as_str() {
                Some("rate_limit_error") => Some(429),
                Some("overloaded_error" | "api_error") => Some(503),
                _ => None,
            };
            return Err(retry::event(error, status, self.answer.started));
        }
        let index = || v["index"].as_u64().context("Missing block index");
        match kind {
            "message_start" => {
                self.message = true;
                self.answer.reply.tokens = message_counts(&v["message"]["usage"]);
                self.answer.started |= self.answer.reply.tokens != Tokens::default();
            }
            "message" => {
                let content = v["content"].as_array().context("Missing content")?;
                for part in content {
                    if part["type"] == "text" {
                        self.answer.text(part["text"].as_str().context("Missing text")?, out);
                    }
                    self.finish_block(Block { item: part.clone(), ..Default::default() })?;
                }
                self.answer.reply.tokens = message_counts(&v["usage"]);
                self.answer.reply.cut_off = v["stop_reason"] == "max_tokens";
                return Ok(true);
            }
            "content_block_start" => {
                self.answer.started = true;
                let item = &v["content_block"];
                if item["type"] == "text" {
                    self.answer.text(item["text"].as_str().unwrap_or(""), out);
                }
                ensure!(self.answer.blocks.len() < TOOL_CALLS_MAX, "Too many open blocks");
                ensure!(
                    self.answer.blocks.insert(index()?, Block { item: item.clone(), ..Default::default() }).is_none(),
                    "Duplicate block"
                );
            }
            "content_block_delta" => {
                let delta = &v["delta"];
                let block = self.answer.blocks.get_mut(&index()?).context("Unknown block")?;
                match delta["type"].as_str() {
                    Some("text_delta") => self.answer.text(delta["text"].as_str().context("Missing text")?, out),
                    Some("input_json_delta") => {
                        block.args.push_str(delta["partial_json"].as_str().context("Missing input")?)
                    }
                    Some("thinking_delta") => {
                        let text = delta["thinking"].as_str().context("Missing thinking")?;
                        block.thinking.push_str(text);
                        out.push(StreamDelta::Thinking(text.into()));
                    }
                    Some("signature_delta") => {
                        block.signature.push_str(delta["signature"].as_str().context("Missing signature")?)
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                let block = self.answer.blocks.remove(&index()?).context("Unknown block")?;
                self.finish_block(block)?;
            }
            "message_delta" => {
                let usage = &v["usage"];
                let tokens = &mut self.answer.reply.tokens;
                if usage["input_tokens"].is_u64() {
                    *tokens = message_counts(usage);
                }
                tokens.output = usage["output_tokens"].as_u64().or(tokens.output);
                tokens.total = tokens.input.zip(tokens.output).map(|(i, o)| i.saturating_add(o));
                self.answer.reply.cut_off =
                    matches!(v["delta"]["stop_reason"].as_str(), Some("max_tokens" | "model_context_window_exceeded"));
            }
            "message_stop" => {
                ensure!(self.message && self.answer.blocks.is_empty(), "Incomplete Messages stream");
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    pub fn finish(self) -> StepResponse {
        self.answer.reply
    }

    fn finish_block(&mut self, mut block: Block) -> anyhow::Result<()> {
        let item = &mut block.item;
        match item["type"].as_str() {
            Some("tool_use") => {
                let args = if block.args.is_empty() { item["input"].to_string() } else { block.args };
                self.answer.call(item, "id", args)?;
            }
            Some("thinking" | "redacted_thinking") => {
                if !block.thinking.is_empty() {
                    item["thinking"] = json!(block.thinking)
                }
                if !block.signature.is_empty() {
                    item["signature"] = json!(block.signature)
                }
                self.answer.reply.reasoning_items.push(block.item);
            }
            _ => {}
        }
        Ok(())
    }
}

/// OpenAI Responses.
#[derive(Default)]
pub(super) struct Responses {
    answer: Answer,
}

impl Responses {
    /// One event of the stream, or the whole response. `true`: the answer is complete.
    pub fn feed(&mut self, v: &Value, out: &mut Vec<StreamDelta>) -> anyhow::Result<bool> {
        let kind = v["type"].as_str().unwrap_or("");
        // An error event has its code and message itself. A response that failed has them in `error`.
        if kind == "error" {
            return Err(self.failed(v));
        }
        if !v["error"].is_null() {
            return Err(self.failed(&v["error"]));
        }
        if kind == "response.failed" {
            return Err(self.failed(&v["response"]["error"]));
        }
        let index = || v["output_index"].as_u64().context("Missing output_index");
        match kind {
            "response.output_text.delta" | "response.refusal.delta" => {
                self.answer.text(v["delta"].as_str().context("Missing delta")?, out)
            }
            "response.reasoning_summary_text.delta" => {
                self.answer.started = true;
                out.push(StreamDelta::Thinking(v["delta"].as_str().context("Missing delta")?.into()));
            }
            "response.output_item.added" | "response.output_item.done" => {
                self.answer.started = true;
                let i = index()?;
                ensure!(
                    self.answer.blocks.len() < TOOL_CALLS_MAX * 3 || self.answer.blocks.contains_key(&i),
                    "Too many output items"
                );
                self.answer.blocks.entry(i).or_default().item = v["item"].clone();
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                self.answer.started = true;
                let args = &mut self.answer.blocks.get_mut(&index()?).context("Missing function call")?.args;
                if kind.ends_with(".done") {
                    *args = v["arguments"].as_str().context("Missing arguments")?.to_owned();
                } else {
                    args.push_str(v["delta"].as_str().context("Missing arguments delta")?);
                }
            }
            "response.completed" | "response.incomplete" | "" | "response" => {
                let final_reply = if v["response"].is_object() { &v["response"] } else { v };
                if final_reply["status"] == "failed" {
                    return Err(self.failed(&final_reply["error"]));
                }
                self.answer.reply.cut_off = kind == "response.incomplete" || final_reply["status"] == "incomplete";
                if self.answer.reply.cut_off && final_reply["incomplete_details"]["reason"] != "max_output_tokens" {
                    bail!("Incomplete Responses answer: {}", final_reply["incomplete_details"]["reason"])
                }
                self.answer.reply.tokens = response_counts(&final_reply["usage"]);
                // The terminal response is authoritative. A gateway may instead send
                // its output only through the preceding indexed events.
                let mut full = String::new();
                if let Some(items) = final_reply["output"].as_array().filter(|items| !items.is_empty()) {
                    for item in items {
                        self.item(item, None, &mut full)?;
                    }
                } else {
                    ensure!(
                        !self.answer.blocks.is_empty() || !self.answer.reply.text.is_empty(),
                        "Missing response output"
                    );
                    for block in std::mem::take(&mut self.answer.blocks).into_values() {
                        self.item(&block.item, Some(block.args), &mut full)?;
                    }
                }
                if let Some(suffix) = full.strip_prefix(&self.answer.reply.text) {
                    self.answer.text(suffix, out);
                } else if !full.is_empty() {
                    bail!("Final output disagrees with streamed text")
                }
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    pub fn finish(self) -> StepResponse {
        self.answer.reply
    }

    /// The codes of an error that Responses says may pass.
    fn failed(&self, error: &Value) -> anyhow::Error {
        let status = match error["code"].as_str() {
            Some("rate_limit_exceeded") => Some(429),
            Some("server_error") => Some(503),
            _ => None,
        };
        retry::event(error, status, self.answer.started)
    }

    fn item(&mut self, item: &Value, args: Option<String>, full: &mut String) -> anyhow::Result<()> {
        match item["type"].as_str() {
            Some("message") => {
                for part in item["content"].as_array().into_iter().flatten() {
                    if let Some(s) = part["text"].as_str().or(part["refusal"].as_str()) {
                        full.push_str(s);
                    }
                }
            }
            Some("function_call") => {
                let arguments = item["arguments"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or(args)
                    .context("Missing function arguments")?;
                self.answer.call(item, "call_id", arguments)?;
            }
            Some("reasoning") if item["encrypted_content"].is_string() => {
                self.answer.reply.reasoning_items.push(item.clone())
            }
            _ => {}
        }
        Ok(())
    }
}

/// What the server counted, in the words of Messages: its input leaves out what the cache took and gave.
fn message_counts(v: &Value) -> Tokens {
    let output = v["output_tokens"].as_u64();
    let cache_write = v["cache_creation_input_tokens"].as_u64();
    let cached = v["cache_read_input_tokens"].as_u64();
    let input = v["input_tokens"]
        .as_u64()
        .map(|n| n.saturating_add(cache_write.unwrap_or(0)).saturating_add(cached.unwrap_or(0)));
    let total = input.zip(output).map(|(i, o)| i.saturating_add(o));
    Tokens { input, output, total, cached: cached.map(|n| n.min(input.unwrap_or(n))), cache_write }
}

/// What the server counted, in the words of Responses.
fn response_counts(v: &Value) -> Tokens {
    let (input, output) = (v["input_tokens"].as_u64(), v["output_tokens"].as_u64());
    let cached = v["input_tokens_details"]["cached_tokens"].as_u64();
    let total = v["total_tokens"].as_u64().or_else(|| input.zip(output).map(|(i, o)| i.saturating_add(o)));
    Tokens { input, output, total, cached: cached.map(|n| n.min(input.unwrap_or(n))), cache_write: None }
}
