//! Streaming and whole-message adapters for Anthropic Messages and OpenAI Responses.
//! The canonical reply contains only text, calls, accounting and transient reasoning.
use super::{
    client::{AssembledToolCall, StepResponse, StreamDelta, TOOL_CALLS_MAX},
    models::Protocol,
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

pub(super) struct Native {
    protocol: Protocol,
    pub reply: StepResponse,
    blocks: BTreeMap<u64, Block>,
    started: bool,
    message: bool,
}

impl Native {
    pub fn new(protocol: Protocol) -> Option<Self> {
        (protocol != Protocol::ChatCompletions).then(|| Self {
            protocol,
            reply: StepResponse::default(),
            blocks: Default::default(),
            started: false,
            message: false,
        })
    }

    pub fn feed(&mut self, v: Value, out: &mut Vec<StreamDelta>) -> anyhow::Result<bool> {
        let kind = v["type"].as_str().unwrap_or("");
        if kind == "error" || !v["error"].is_null() {
            return Err(retry::event(&v, self.started));
        }
        if kind == "response.failed" {
            return Err(retry::event(&v["response"], self.started));
        }
        match self.protocol {
            Protocol::Anthropic => self.messages(&v, kind, out),
            Protocol::Responses => self.responses(&v, kind, out),
            Protocol::ChatCompletions => unreachable!(),
        }
    }

    fn text(&mut self, s: &str, out: &mut Vec<StreamDelta>) {
        if !s.is_empty() {
            self.started = true;
            self.reply.text.push_str(s);
            out.push(StreamDelta::Text(s.into()));
        }
    }

    fn call(&mut self, item: &Value, id: &str, args: String) -> anyhow::Result<()> {
        ensure!(self.reply.tool_calls.len() < TOOL_CALLS_MAX, "Too many tool calls");
        let name = item["name"].as_str().filter(|s| !s.is_empty()).context("Missing tool name")?;
        let id = item[id].as_str().filter(|s| !s.is_empty()).context("Missing tool call id")?;
        self.reply.tool_calls.push(AssembledToolCall { id: id.into(), name: name.into(), arguments: args });
        Ok(())
    }

    fn messages(&mut self, v: &Value, kind: &str, out: &mut Vec<StreamDelta>) -> anyhow::Result<bool> {
        let index = || v["index"].as_u64().context("Missing block index");
        match kind {
            "message_start" => {
                self.message = true;
                self.reply.tokens = counts(&v["message"]["usage"], true);
                self.started |= self.reply.tokens != Tokens::default();
            }
            "message" => {
                let content = v["content"].as_array().context("Missing content")?;
                for part in content {
                    if part["type"] == "text" {
                        self.text(part["text"].as_str().context("Missing text")?, out);
                    }
                    self.finish_block(Block { item: part.clone(), ..Default::default() })?;
                }
                self.reply.tokens = counts(&v["usage"], true);
                self.reply.cut_off = v["stop_reason"] == "max_tokens";
                return Ok(true);
            }
            "content_block_start" => {
                self.started = true;
                let item = &v["content_block"];
                if item["type"] == "text" {
                    self.text(item["text"].as_str().unwrap_or(""), out);
                }
                ensure!(self.blocks.len() < TOOL_CALLS_MAX, "Too many open blocks");
                ensure!(
                    self.blocks.insert(index()?, Block { item: item.clone(), ..Default::default() }).is_none(),
                    "Duplicate block"
                );
            }
            "content_block_delta" => {
                let delta = &v["delta"];
                let block = self.blocks.get_mut(&index()?).context("Unknown block")?;
                match delta["type"].as_str() {
                    Some("text_delta") => self.text(delta["text"].as_str().context("Missing text")?, out),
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
                let block = self.blocks.remove(&index()?).context("Unknown block")?;
                self.finish_block(block)?;
            }
            "message_delta" => {
                let usage = &v["usage"];
                let tokens = &mut self.reply.tokens;
                if usage["input_tokens"].is_u64() {
                    *tokens = counts(usage, true);
                }
                tokens.output = usage["output_tokens"].as_u64().or(tokens.output);
                tokens.total = tokens.input.zip(tokens.output).map(|(i, o)| i.saturating_add(o));
                self.reply.cut_off =
                    matches!(v["delta"]["stop_reason"].as_str(), Some("max_tokens" | "model_context_window_exceeded"));
            }
            "message_stop" => {
                ensure!(self.message && self.blocks.is_empty(), "Incomplete Messages stream");
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    }

    fn finish_block(&mut self, mut block: Block) -> anyhow::Result<()> {
        let item = &mut block.item;
        match item["type"].as_str() {
            Some("tool_use") => {
                let args = if block.args.is_empty() { item["input"].to_string() } else { block.args };
                self.call(item, "id", args)?;
            }
            Some("thinking" | "redacted_thinking") => {
                if !block.thinking.is_empty() {
                    item["thinking"] = json!(block.thinking)
                }
                if !block.signature.is_empty() {
                    item["signature"] = json!(block.signature)
                }
                self.reply.reasoning_items.push(block.item);
            }
            _ => {}
        }
        Ok(())
    }

    fn responses(&mut self, v: &Value, kind: &str, out: &mut Vec<StreamDelta>) -> anyhow::Result<bool> {
        let index = || v["output_index"].as_u64().context("Missing output_index");
        match kind {
            "response.output_text.delta" | "response.refusal.delta" => {
                self.text(v["delta"].as_str().context("Missing delta")?, out)
            }
            "response.reasoning_summary_text.delta" => {
                self.started = true;
                out.push(StreamDelta::Thinking(v["delta"].as_str().context("Missing delta")?.into()));
            }
            "response.output_item.added" | "response.output_item.done" => {
                self.started = true;
                let i = index()?;
                ensure!(
                    self.blocks.len() < TOOL_CALLS_MAX * 3 || self.blocks.contains_key(&i),
                    "Too many output items"
                );
                self.blocks.entry(i).or_default().item = v["item"].clone();
            }
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                self.started = true;
                let args = &mut self.blocks.get_mut(&index()?).context("Missing function call")?.args;
                if kind.ends_with(".done") {
                    *args = v["arguments"].as_str().context("Missing arguments")?.to_owned();
                } else {
                    args.push_str(v["delta"].as_str().context("Missing arguments delta")?);
                }
            }
            "response.completed" | "response.incomplete" | "" | "response" => {
                let final_reply = if v["response"].is_object() { &v["response"] } else { v };
                if final_reply["status"] == "failed" {
                    return Err(retry::event(final_reply, self.started));
                }
                self.reply.cut_off = kind == "response.incomplete" || final_reply["status"] == "incomplete";
                if self.reply.cut_off && final_reply["incomplete_details"]["reason"] != "max_output_tokens" {
                    bail!("Incomplete Responses answer: {}", final_reply["incomplete_details"]["reason"])
                }
                self.reply.tokens = counts(&final_reply["usage"], false);
                // The terminal response is authoritative. A gateway may instead send
                // its output only through the preceding indexed events.
                let mut full = String::new();
                if let Some(items) = final_reply["output"].as_array().filter(|items| !items.is_empty()) {
                    for item in items {
                        self.item(item, None, &mut full)?;
                    }
                } else {
                    ensure!(!self.blocks.is_empty() || !self.reply.text.is_empty(), "Missing response output");
                    for block in std::mem::take(&mut self.blocks).into_values() {
                        self.item(&block.item, Some(block.args), &mut full)?;
                    }
                }
                if let Some(suffix) = full.strip_prefix(&self.reply.text) {
                    self.text(suffix, out);
                } else if !full.is_empty() {
                    bail!("Final output disagrees with streamed text")
                }
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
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
                self.call(item, "call_id", arguments)?;
            }
            Some("reasoning") if item["encrypted_content"].is_string() => self.reply.reasoning_items.push(item.clone()),
            _ => {}
        }
        Ok(())
    }
}

fn counts(v: &Value, anthropic: bool) -> Tokens {
    let output = v["output_tokens"].as_u64();
    let cache_write = v["cache_creation_input_tokens"].as_u64();
    let cached = if anthropic {
        v["cache_read_input_tokens"].as_u64()
    } else {
        v["input_tokens_details"]["cached_tokens"].as_u64()
    };
    let input = v["input_tokens"].as_u64().map(|n| {
        if anthropic { n.saturating_add(cache_write.unwrap_or(0)).saturating_add(cached.unwrap_or(0)) } else { n }
    });
    let total = v["total_tokens"].as_u64().or_else(|| input.zip(output).map(|(i, o)| i.saturating_add(o)));
    Tokens { input, output, total, cached: cached.map(|n| n.min(input.unwrap_or(n))), cache_write }
}
