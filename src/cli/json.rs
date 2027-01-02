//! Newline-delimited events for non-interactive consumers. Image bytes and
//! private reasoning are deliberately omitted by default.
use crate::{
    Event,
    usage::{COST_PER_DOLLAR, Usage},
};
use serde_json::json;
use std::io::{self, Write};

pub(super) fn budget(value: &str) -> Result<u128, String> {
    let (whole, part) = value.split_once('.').unwrap_or((value, ""));
    let error = "--max-budget-usd requires a positive decimal with up to eight decimal places";
    if part.len() > 8 || !whole.bytes().chain(part.bytes()).all(|b| b.is_ascii_digit()) {
        return Err(error.into());
    }
    format!("{whole}{part:0<8}").parse::<u128>().ok().filter(|&n| n > 0).ok_or_else(|| error.to_owned())
}

fn usd(usage: &Usage) -> Option<u128> {
    usage.tokens.cost(usage.price?)
}

pub(super) fn emit(out: &mut dyn Write, event: &Event, thinking: bool, requests: &[Usage]) -> io::Result<()> {
    let total = || {
        requests
            .iter()
            .try_fold(0u128, |sum, request| sum.checked_add(usd(request)?))
            .map(|cost| cost as f64 / COST_PER_DOLLAR as f64)
    };
    let line = match event {
        Event::Started { session, model } => json!({"type":"started","session":session,"model":model}),
        Event::Text(text) => json!({"type":"text","text":text}),
        Event::Thinking(text) if thinking => json!({"type":"thinking","text":text}),
        Event::Usage(usage) => {
            json!({"type":"usage","usage":usage,"cost_usd":usd(usage).map(|n|n as f64/COST_PER_DOLLAR as f64)})
        }
        Event::Context { tokens } => json!({"type":"context","tokens":tokens}),
        Event::PlanUpdated(plan) => json!({"type":"plan","plan":plan}),
        Event::ToolCall { id, name, summary } => json!({"type":"tool_call","id":id,"name":name,"summary":summary}),
        Event::Diagnostics { id, path, text } => json!({"type":"diagnostics","id":id,"path":path,"text":text}),
        Event::ToolOutput { id, stderr, text } => {
            json!({"type":"tool_output","id":id,"stream":if *stderr{"stderr"}else{"stdout"},"text":text})
        }
        Event::ToolTask { id, task_id, status, message } => {
            json!({"type":"tool_task","id":id,"task_id":task_id,"status":status.to_string(),"message":message})
        }
        Event::ToolProgress { id, progress, total, message } => {
            json!({"type":"tool_progress","id":id,"progress":progress,"total":total,"message":message})
        }
        Event::ToolResult { id, output, failed, warning } => {
            json!({"type":"tool_result","id":id,"output":output,"failed":failed,"warning":warning})
        }
        Event::ToolImage { id, bytes } => json!({"type":"tool_image","id":id,"size":bytes.len()}),
        Event::Done { note } => json!({"type":"done","note":note,"total_cost_usd":total()}),
        Event::Failed(error) => json!({"type":"error","error":error,"total_cost_usd":total()}),
        Event::NeedsApproval(_) | Event::Thinking(_) | Event::Steered(_) | Event::NeedsInput(_) => return Ok(()),
    };
    writeln!(out, "{line}")?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{Mode, Options, Session, Turn};
    use crate::turn::engine::tests::scripted;
    #[test]
    fn exact_decimal_limits_and_one_json_object_per_line() {
        for value in ["-1", "NaN", "0", "1.000000001", "1e-5", ""] {
            assert!(budget(value).is_err())
        }
        assert_eq!(budget(".00000001"), Ok(1));
        let response = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hello\\nworld\"}}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n",
            "data: [DONE]\n"
        );
        let (engine, _, request) = scripted(vec![response.into()]);
        let mut config = std::fs::OpenOptions::new().append(true).open(engine.models_store().path()).unwrap();
        writeln!(config, "price={{input=100,output=200}}").unwrap();
        // The engine of a run is made with the budget of its options (`cli::engine`).
        let engine = engine.with_budget(Some(1400));
        let options = Options { stream_json: true, home: request.workspace.clone(), ..Default::default() };
        let mut out = Vec::new();
        let end = Turn { engine: &engine, options: &options, request, skill: None }
            .run(&mut Session::new(Mode::Default), None, &mut out, &mut Vec::new())
            .unwrap();
        assert!(end.failed);
        let lines = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(lines[0]["type"], "started");
        assert_eq!(lines[1]["text"], "hello\nworld");
        assert_eq!(lines.last().unwrap()["type"], "error");
        assert_eq!(lines.last().unwrap()["total_cost_usd"], 0.000014);
    }
}
