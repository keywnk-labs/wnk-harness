//! Translate the harness's canonical transcript at the network boundary.
//! Never mutate saved history when switching providers.
use super::client::ChatBody;
use super::models::Protocol;
use anyhow::{Context, bail, ensure};
use serde_json::{Value, json};

pub(super) fn encode(protocol: Protocol, body: &ChatBody<'_>) -> anyhow::Result<String> {
    if protocol == Protocol::ChatCompletions {
        return Ok(serde_json::to_string(body)?);
    }
    let mut fields = body.fields.clone();
    for key in ["stream_options", "messages", "tools", "tool_choice", "input", "system"] {
        fields.remove(key);
    }
    let mut payload = Value::Object(fields);
    let calls = body.tools.and_then(Value::as_array);
    let effort = payload.as_object_mut().unwrap().remove("reasoning_effort");
    match protocol {
        Protocol::Anthropic => {
            if let Some(effort) = effort {
                payload["output_config"]["effort"] = effort;
            }
            if let Some(tools) = calls {
                payload["tools"] = Value::Array(
                    tools
                        .iter()
                        .map(|tool| {
                            let f = &tool["function"];
                            json!({"name":f["name"],"description":f["description"],"input_schema":f["parameters"]})
                        })
                        .collect(),
                );
            }
            let (system, messages) = anthropic(body.messages)?;
            if !system.is_empty() {
                payload["system"] = json!(system);
            }
            payload["messages"] = Value::Array(messages);
        }
        Protocol::Responses => {
            if let Some(effort) = effort {
                payload["reasoning"]["effort"] = effort;
            }
            if let Some(limit) = payload.as_object_mut().unwrap().remove("max_tokens") {
                payload["max_output_tokens"] = limit;
            }
            payload["store"] = json!(false);
            if let Some(tools) = calls {
                payload["tools"]=Value::Array(tools.iter().map(|tool|{
                    let f=&tool["function"];
                    json!({"type":"function","name":f["name"],"description":f["description"],"parameters":f["parameters"],"strict":false})
                }).collect());
            }
            if payload["include"].is_null() {
                payload["include"] = json!([])
            }
            let include = payload["include"].as_array_mut().context("include must be an array")?;
            if !include.iter().any(|s| s == "reasoning.encrypted_content") {
                include.push(json!("reasoning.encrypted_content"));
            }
            payload["input"] = Value::Array(responses(body.messages)?);
        }
        Protocol::ChatCompletions => unreachable!(),
    }
    Ok(serde_json::to_string(&payload)?)
}

fn parts(content: &Value, anthropic: bool) -> anyhow::Result<Vec<Value>> {
    let text = |s: &str| json!({"type":if anthropic{"text"}else{"input_text"},"text":s});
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
            Some("image_url") => {
                let url = part["image_url"]["url"].as_str().context("Missing image URL")?;
                if anthropic {
                    let (mime, data) = url
                        .strip_prefix("data:")
                        .and_then(|s| s.split_once(";base64,"))
                        .context("Expected an inline image")?;
                    result.push(json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}}));
                } else {
                    result.push(json!({"type":"input_image","image_url":url}));
                }
            }
            _ => bail!("Unsupported message part"),
        }
    }
    Ok(result)
}

fn anthropic(messages: &[Value]) -> anyhow::Result<(Vec<Value>, Vec<Value>)> {
    let mut system = Vec::new();
    let mut result: Vec<Value> = Vec::new();
    for msg in messages {
        let role = msg["role"].as_str().context("Missing role")?;
        let mut blocks = Vec::new();
        match role {
            "system" => {
                system.extend(parts(&msg["content"], true)?);
                continue;
            }
            "tool" => {
                blocks.push(json!({"type":"tool_result","tool_use_id":msg["tool_call_id"],"content":msg["content"]}))
            }
            "assistant" => {
                blocks.extend(msg["_wnk_reasoning"].as_array().into_iter().flatten().cloned());
                blocks.extend(parts(&msg["content"], true)?);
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
            "user" => blocks.extend(parts(&msg["content"], true)?),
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
                input.extend(msg["_wnk_reasoning"].as_array().into_iter().flatten().cloned());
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
                    Value::Array(parts(&msg["content"], false)?)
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
