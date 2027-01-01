//! Call a tool to its end: answer what the server asks in between, and poll the task that it
//! makes of the call, without replaying the original tool call.
use super::{Error, client::Service, operations::failure, trust::Secrets};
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

/// Ask the server to end a task. Its answer says only that it heard.
pub(super) async fn cancel(service: &Service, id: &str, secrets: &Secrets) -> Result<(), Error> {
    service.cancel_task(CancelTaskParams::new(id)).await.map_err(|e| failure(e, secrets))?;
    Ok(())
}

/// Wait again for a task that an earlier call made.
pub(super) async fn resume(
    service: &Service,
    id: &str,
    secrets: &Secrets,
    active: &mut Option<String>,
) -> Result<CallToolResult, Error> {
    *active = Some(id.to_owned());
    follow(service, id.to_owned(), Duration::ZERO, secrets).await
}

pub(super) async fn call(
    service: &Service,
    name: String,
    args: JsonObject,
    secrets: &Secrets,
    active: &mut Option<String>,
) -> Result<CallToolResult, Error> {
    let fail = |e| failure(e, secrets);
    // Every call goes this way. A server may answer at once, ask for input first, or, with the
    // tasks extension, make a task of the call. Only input_required permits a continuation.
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
