//! Poll a server-created tool task without replaying the original tool call.
use super::{
    Error,
    client::Service,
    operations::{failure, required},
    trust::Secrets,
};
use rmcp::model::*;
use serde_json::{Value, json};
use std::{collections::HashSet, time::Duration};

fn invalid(reason: &str) -> Error {
    Error::Call(format!("invalid task response: {reason}"))
}

pub(super) async fn cancel_pending(service: &Service, id: String) {
    // Acknowledgment only confirms receipt. Never keep a stopped turn waiting indefinitely.
    let _ = tokio::time::timeout(Duration::from_secs(1), service.cancel_task(CancelTaskParams::new(id))).await;
}

async fn answer(service: &Service, requests: InputRequests) -> Result<InputResponses, Error> {
    let mut responses = InputResponses::new();
    for (key, request) in requests {
        let InputRequest::Elicitation(elicit) = request else {
            return Err(invalid("unsupported input request"));
        };
        let reply = service.service().elicit(elicit.params).await;
        responses.insert(key, json!(reply));
    }
    Ok(responses)
}

pub(super) async fn call(
    service: &Service,
    name: String,
    args: JsonObject,
    secrets: &Secrets,
    active: &mut Option<String>,
) -> Result<CallToolResult, Error> {
    let fail = |e| failure(e, secrets);
    match name.as_str() {
        "tasks/cancel" => {
            let id = required(&args, "taskId")?;
            service.cancel_task(CancelTaskParams::new(id)).await.map_err(fail)?;
            return Ok(CallToolResult::success(vec![ContentBlock::text(
                "Cancellation requested. The server may still be working.",
            )]));
        }
        "tasks/get" => {
            let id = required(&args, "taskId")?.to_owned();
            *active = Some(id.clone());
            return follow(service, id, Duration::ZERO, secrets).await;
        }
        _ => {}
    }

    // A server with the extension may return an ordinary result or an MRTR round
    // before materializing a task. Only input_required permits a continuation.
    let mut params = CallToolRequestParams::new(name).with_arguments(args);
    for round in 0..DEFAULT_MRTR_MAX_ROUNDS {
        match service.call_tool_once(params.clone()).await.map_err(fail)? {
            CallToolResponse::Complete(result) => return Ok(result),
            CallToolResponse::Task(created) => {
                let task = created.task;
                if task.task_id.is_empty() {
                    return Err(invalid("empty task ID"));
                }
                *active = Some(task.task_id.clone());
                service.service().task(&task);
                let delay = if task.status == TaskStatus::Working { interval(&task) } else { Duration::ZERO };
                return follow(service, task.task_id, delay, secrets).await;
            }
            CallToolResponse::InputRequired(input) => {
                if round + 1 == DEFAULT_MRTR_MAX_ROUNDS {
                    break;
                }
                let replies = answer(service, input.input_requests.unwrap_or_default()).await?;
                if replies.is_empty() {
                    if input.request_state.is_none() {
                        return Err(invalid("empty input request"));
                    }
                    tokio::time::sleep(Duration::from_millis(100 << round.min(4))).await;
                }
                params.input_responses = (!replies.is_empty()).then_some(replies);
                params.request_state = input.request_state;
            }
            _ => return Err(invalid("unrecognized result")),
        }
    }
    Err(invalid("input round limit reached"))
}

fn interval(task: &Task) -> Duration {
    Duration::from_millis(task.poll_interval_ms.unwrap_or(1000).max(50))
}

async fn follow(
    service: &Service,
    id: String,
    mut delay: Duration,
    secrets: &Secrets,
) -> Result<CallToolResult, Error> {
    let mut sent = HashSet::new();
    let mut last = None;
    let fail = |e| failure(e, secrets);
    loop {
        tokio::time::sleep(delay).await;
        let detail = service.get_task(GetTaskParams::new(&id)).await.map_err(fail)?.task;
        let task = &detail.task;
        if task.task_id != id {
            return Err(invalid("task ID changed"));
        }
        delay = interval(task);
        let state = (task.status, task.status_message.clone());
        if last.as_ref() != Some(&state) {
            service.service().task(task);
            last = Some(state);
        }
        match detail.payload {
            TaskPayload::Working => {}
            TaskPayload::Completed { result } => {
                return serde_json::from_value(Value::Object(result))
                    .map_err(|_| invalid("expected a final tool result"));
            }
            TaskPayload::Failed { error } => {
                let message = error.get("message").and_then(Value::as_str).unwrap_or("unknown error");
                return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                    "Task failed: {}",
                    super::reason(message, secrets)
                ))]));
            }
            TaskPayload::Cancelled => {
                return Ok(CallToolResult::error(vec![ContentBlock::text("Task cancelled by server")]));
            }
            TaskPayload::InputRequired { mut input_requests } => {
                // Acknowledgments are eventually consistent. A lagging poll can still
                // report the same input ID after its answer was accepted.
                input_requests.retain(|k, _| !sent.contains(k));
                if input_requests.is_empty() {
                    continue;
                }
                let replies = answer(service, input_requests).await?;
                sent.extend(replies.keys().cloned());
                service.update_task(UpdateTaskParams::new(&id, replies)).await.map_err(fail)?;
            }
            _ => return Err(invalid("unrecognized status")),
        }
    }
}
