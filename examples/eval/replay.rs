//! Exercise the real agent and its tools offline. Fail the run if the replay
//! asks for a tool missing from the request, even if the final text matches.
use super::Case;
use anyhow::{Result, ensure};
use wnk_harness::{
    Cancel,
    llm::{
        client::{AssembledToolCall, ChatBody, StepResponse, StreamDelta, Transport},
        discovery::Metadata,
        models::ResolvedModel,
    },
};

impl Transport for Case {
    fn probe_models(&self, _: &str, _: Option<&str>, _: &[(String, String)]) -> Result<Vec<Metadata>, String> {
        Ok(vec![Metadata { id: "script".into(), ..Default::default() }])
    }

    fn stream_chat(
        &self,
        _: &ResolvedModel,
        body: &ChatBody<'_>,
        step: usize,
        _: &Cancel,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<StepResponse> {
        let mut reply = StepResponse {
            reasoning_items: Vec::new(),
            reasoning_content: None,
            text: String::new(),
            tool_calls: Vec::new(),
            tokens: Default::default(),
            cut_off: false,
        };
        if let Some(call) = self.calls.get(step - 1) {
            let offered = body.tools.and_then(|v| v.as_array());
            ensure!(
                offered.is_some_and(|tools| tools.iter().any(|t| t["function"]["name"] == call.tool)),
                "Missing tool in request"
            );
            reply.tool_calls.push(AssembledToolCall {
                id: format!("step-{step}"),
                name: call.tool.clone(),
                arguments: call.args.to_string(),
            });
        } else {
            ensure!(step == self.calls.len() + 1, "Unexpected extra model request");
            reply.text.clone_from(&self.answer);
            on_delta(StreamDelta::Text(self.answer.clone()));
        }
        Ok(reply)
    }
}
