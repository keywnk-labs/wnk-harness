//! Translate the harness's canonical transcript at the network boundary.
//! Never mutate saved history when switching providers.
use super::client::ChatBody;
use super::models::Protocol;
use anyhow::{Context, bail, ensure};
use serde_json::{Value, json};

pub(super) fn encode(protocol: Protocol, body: &ChatBody<'_>) -> anyhow::Result<String> {
    Ok(match protocol {
        Protocol::ChatCompletions => serde_json::to_string(body)?,
        Protocol::Anthropic => serde_json::to_string(&messages_request(body)?)?,
        Protocol::Responses => serde_json::to_string(&responses_request(body)?)?,
    })
}

/// The fields of a request that every protocol takes as they are, and the effort that each names its own way.
fn common(body: &ChatBody<'_>) -> (serde_json::Map<String, Value>, Option<Value>) {
    let mut fields = body.fields.clone();
    // The two that a request is given for Chat Completions alone.
    for key in ["stream_options", "tool_choice"] {
        fields.remove(key);
    }
    let effort = fields.remove("reasoning_effort");
    (fields, effort)
}

/// The functions a request offers, each as `shape` gives it for the protocol.
fn functions(body: &ChatBody<'_>, shape: fn(&Value) -> Value) -> Option<Value> {
    let tools = body.tools.and_then(Value::as_array)?;
    Some(Value::Array(tools.iter().map(|tool| shape(&tool["function"])).collect()))
}

fn messages_request(body: &ChatBody<'_>) -> anyhow::Result<Value> {
    let (fields, effort) = common(body);
    let mut payload = Value::Object(fields);
    if let Some(effort) = effort {
        payload["output_config"]["effort"] = effort;
    }
    let tool = |f: &Value| json!({"name":f["name"],"description":f["description"],"input_schema":f["parameters"]});
    if let Some(tools) = functions(body, tool) {
        payload["tools"] = tools;
    }
    let (system, messages) = anthropic(body.messages)?;
    if !system.is_empty() {
        payload["system"] = json!(system);
    }
    payload["messages"] = Value::Array(messages);
    Ok(payload)
}

fn responses_request(body: &ChatBody<'_>) -> anyhow::Result<Value> {
    let (mut fields, effort) = common(body);
    let limit = fields.remove("max_tokens");
    let mut payload = Value::Object(fields);
    if let Some(effort) = effort {
        payload["reasoning"]["effort"] = effort;
    }
    if let Some(limit) = limit {
        payload["max_output_tokens"] = limit;
    }
    payload["store"] = json!(false);
    let tool = |f: &Value| {
        json!({"type":"function","name":f["name"],"description":f["description"],
            "parameters":f["parameters"],"strict":false})
    };
    if let Some(tools) = functions(body, tool) {
        payload["tools"] = tools;
    }
    if payload["include"].is_null() {
        payload["include"] = json!([])
    }
    let include = payload["include"].as_array_mut().context("include must be an array")?;
    if !include.iter().any(|s| s == "reasoning.encrypted_content") {
        include.push(json!("reasoning.encrypted_content"));
    }
    payload["input"] = Value::Array(responses(body.messages)?);
    Ok(payload)
}

/// The parts of a message's content. `text` is what the protocol calls a part of text, and
/// `image` makes its part for an image from the URL.
fn parts(content: &Value, text: &str, image: fn(&str) -> anyhow::Result<Value>) -> anyhow::Result<Vec<Value>> {
    let text = |s: &str| json!({"type":text,"text":s});
    let mut result = Vec::new();
    if let Some(s) = content.as_str().filter(|s| !s.is_empty()) {
        result.push(text(s));
    }
    for part in content.as_array().into_iter().flatten() {
        match part["type"].as_str() {
            Some("text") => {
                if let Some(s) = part["text"].as_str().filter(|s| !s.is_empty()) {
                    result.push(text(s));
                }
            }
            Some("image_url") => result.push(image(part["image_url"]["url"].as_str().context("Missing image URL")?)?),
            _ => bail!("Unsupported message part"),
        }
    }
    Ok(result)
}

fn message_parts(content: &Value) -> anyhow::Result<Vec<Value>> {
    parts(content, "text", |url| {
        let (mime, data) =
            url.strip_prefix("data:").and_then(|s| s.split_once(";base64,")).context("Expected an inline image")?;
        Ok(json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}))
    })
}

fn response_parts(content: &Value) -> anyhow::Result<Vec<Value>> {
    parts(content, "input_text", |url| Ok(json!({"type":"input_image","image_url":url})))
}

fn anthropic(messages: &[Value]) -> anyhow::Result<(Vec<Value>, Vec<Value>)> {
    let mut system = Vec::new();
    let mut result: Vec<Value> = Vec::new();
    for msg in messages {
        let role = msg["role"].as_str().context("Missing role")?;
        let mut blocks = Vec::new();
        match role {
            "system" => {
                system.extend(message_parts(&msg["content"])?);
                continue;
            }
            "tool" => {
                blocks.push(json!({"type":"tool_result","tool_use_id":msg["tool_call_id"],"content":msg["content"]}))
            }
            "assistant" => {
                blocks.extend(msg[super::client::REASONING].as_array().into_iter().flatten().cloned());
                blocks.extend(message_parts(&msg["content"])?);
                for call in msg["tool_calls"].as_array().into_iter().flatten() {
                    let f = &call["function"];
                    // Invalid arguments were already reported as a failed call by the runner.
                    let input = serde_json::from_str::<Value>(f["arguments"].as_str().unwrap_or(""))
                        .ok()
                        .filter(Value::is_object)
                        .unwrap_or_else(|| json!({}));
                    blocks.push(json!({"type":"tool_use","id":call["id"],"name":f["name"],"input":input}));
                }
            }
            "user" => blocks.extend(message_parts(&msg["content"])?),
            _ => bail!("Unknown role {role}"),
        }
        if blocks.is_empty() {
            continue;
        }
        let role = if role == "tool" { "user" } else { role };
        if let Some(last) = result.last_mut().filter(|last| last["role"] == role) {
            last["content"].as_array_mut().unwrap().extend(blocks)
        } else {
            result.push(json!({"role":role,"content":blocks}))
        }
    }
    ensure!(!result.is_empty(), "No messages to send");
    Ok((system, result))
}

fn responses(messages: &[Value]) -> anyhow::Result<Vec<Value>> {
    let mut input = Vec::new();
    for msg in messages {
        match msg["role"].as_str() {
            Some("tool") => {
                input.push(json!({"type":"function_call_output","call_id":msg["tool_call_id"],"output":msg["content"]}))
            }
            Some("assistant") => {
                input.extend(msg[super::client::REASONING].as_array().into_iter().flatten().cloned());
                if let Some(text) = msg["content"].as_str().filter(|s| !s.is_empty()) {
                    input.push(json!({"role":"assistant","content":text}));
                }
                for call in msg["tool_calls"].as_array().into_iter().flatten() {
                    let f = &call["function"];
                    input.push(json!({"type":"function_call","call_id":call["id"],"name":f["name"],"arguments":f["arguments"]}));
                }
            }
            Some("user" | "system") => {
                let content = if msg["content"].is_array() {
                    Value::Array(response_parts(&msg["content"])?)
                } else {
                    msg["content"].clone()
                };
                input.push(json!({"role":msg["role"],"content":content}));
            }
            _ => bail!("Missing or unsupported role"),
        }
    }
    Ok(input)
}
