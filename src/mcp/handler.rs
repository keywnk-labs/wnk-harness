//! Requests from a server are scoped to the active approved call.
use super::{Authorized, Error, client::Notice};
use crate::{
    tools::ToolEvent,
    util::{cut, lock},
};
use rmcp::{
    ClientHandler, ErrorData, RoleClient,
    model::*,
    service::{NotificationContext, RequestContext},
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};
use tokio::sync::{oneshot, watch};

/// The most of a question of a server that a host is shown.
const QUESTION_MAX: usize = 4096;

/// The call that a connection runs now. It runs one at a time, so what the server reports
/// or asks while there is one is about that call.
struct Active {
    host: mpsc::Sender<Notice>,
    /// The progress that the host was told last. It only rises.
    progress: Option<f64>,
}

pub(super) struct Handler {
    plan: Arc<Authorized>,
    current: Mutex<Option<Active>>,
    waiting: watch::Sender<usize>,
}

impl Handler {
    pub fn new(plan: Arc<Authorized>) -> Self {
        Self { plan, current: Mutex::default(), waiting: watch::channel(0).0 }
    }

    fn progress(&self, progress: f64, total: Option<f64>, message: Option<&str>) {
        let mut current = lock(&self.current);
        let Some(active) = current.as_mut().filter(|active| active.progress.is_none_or(|told| progress > told)) else {
            return;
        };
        active.progress = Some(progress);
        let message = message.map(|s| cut(&self.plan.secrets.clean(s), 300).replace(char::is_control, " "));
        let _ = active.host.send(Notice::Update(ToolEvent::Progress { progress, total, message }));
    }

    pub fn task(&self, task: &Task) {
        if let Some(active) = lock(&self.current).as_ref() {
            let clean = |s: &str| cut(&self.plan.secrets.clean(s), 300).replace(char::is_control, " ");
            // A status that is new to the SDK is of a task that is not over.
            let status = match task.status {
                TaskStatus::InputRequired => crate::tools::TaskStatus::InputRequired,
                TaskStatus::Completed => crate::tools::TaskStatus::Completed,
                TaskStatus::Failed => crate::tools::TaskStatus::Failed,
                TaskStatus::Cancelled => crate::tools::TaskStatus::Cancelled,
                _ => crate::tools::TaskStatus::Working,
            };
            let event = ToolEvent::Task {
                task_id: clean(&task.task_id),
                status,
                message: task.status_message.as_deref().map(clean),
            };
            let _ = active.host.send(Notice::Update(event));
        }
    }

    pub fn begin(&self, host: mpsc::Sender<Notice>) {
        *lock(&self.current) = Some(Active { host, progress: None });
    }
    pub fn end(&self) {
        *lock(&self.current) = None;
    }

    // Only time spent waiting on the server counts toward the call deadline.
    pub async fn timed<T>(&self, seconds: u64, operation: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        let mut state = self.waiting.subscribe();
        let mut remaining = Duration::from_secs(seconds);
        tokio::pin!(operation);
        loop {
            let active = *state.borrow_and_update() == 0;
            let start = tokio::time::Instant::now();
            tokio::select! {
                result=&mut operation => return result,
                _=tokio::time::sleep(remaining),if active =>return Err(Error::Timeout),
                _=state.changed()=>if active { remaining=remaining.saturating_sub(start.elapsed()); },
            }
        }
    }

    async fn ask(&self, text: String, options: Vec<String>) -> Option<String> {
        let sender = lock(&self.current).as_ref()?.host.clone();
        // One line that a host can show, as a question of the model is: what the server wrote
        // on several lines is joined, and what is too long ends early. The user still decides.
        let question = format!("MCP {} — {}", self.plan.name, self.plan.secrets.clean(&text));
        let question = cut(&question.replace(char::is_control, " "), QUESTION_MAX);
        let (tx, rx) = oneshot::channel();
        sender.send(Notice::Input(ToolEvent::Input { question, options }, tx)).ok()?;
        self.waiting.send_modify(|n| *n += 1);
        let answer = rx.await.ok().flatten();
        self.waiting.send_modify(|n| *n -= 1);
        answer
    }

    pub(super) async fn elicit(&self, request: ElicitRequestParams) -> ElicitResult {
        let decline = || ElicitResult::new(ElicitationAction::Decline);
        let accept = || ElicitResult::new(ElicitationAction::Accept);
        match request {
            ElicitRequestParams::FormElicitationParams { message, requested_schema, .. } => {
                let schema = json!(requested_schema);
                // The fields are last: they are what a long question loses.
                let text = format!(
                    "{} — {}. {} {}",
                    cut(&message, 500),
                    tr!("Reply with JSON or one value", "請輸入 JSON 或單一欄位值"),
                    tr!("Never send secrets.", "請勿輸入機密資料。"),
                    schema
                );
                let Some(answer) = self.ask(text, vec![]).await else { return decline() };
                match form(&schema, &answer) {
                    Some(values) => accept().with_content(values),
                    None => decline(),
                }
            }
            ElicitRequestParams::UrlElicitationParams { message, url, .. } => {
                if !url::Url::parse(&url)
                    .is_ok_and(|u| u.scheme() == "https" && u.username().is_empty() && u.password().is_none())
                {
                    return decline();
                }
                let question = format!(
                    "{} — {} {}",
                    cut(&message, 500),
                    url,
                    tr!("Confirm after completing in your browser.", "在瀏覽器完成後才確認。")
                );
                let yes = tr!("Completed", "已完成");
                match self.ask(question, vec![yes.into(), tr!("Decline", "拒絕").into()]).await {
                    Some(reply) if reply == yes => accept(),
                    _ => decline(),
                }
            }
            _ => decline(),
        }
    }
}

/// What the user typed, as the content of a form: a JSON object, or one value for a form of one
/// field. The server checks the values, as it knows all the rules of its schema and can say
/// which one was not kept. Only what is no content at all is not sent.
fn form(schema: &Value, answer: &str) -> Option<Value> {
    let typed = serde_json::from_str::<Value>(answer).ok();
    if typed.as_ref().is_some_and(Value::is_object) {
        return typed;
    }
    let fields = schema["properties"].as_object()?;
    let (key, field) = fields.iter().next().filter(|_| fields.len() == 1)?;
    let value = match typed {
        Some(value) if field["type"] != "string" => value,
        _ => Value::String(answer.into()),
    };
    Some(json!({ (key): value }))
}

impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        let mut caps = ClientCapabilities::default();
        caps.extensions = Some(ExtensionCapabilities::from([(TASKS_EXTENSION_ID.into(), JsonObject::new())]));
        caps.elicitation = Some(
            ElicitationCapability::new()
                .with_form(FormElicitationCapability::new())
                .with_url(UrlElicitationCapability::new()),
        );
        ClientConfig::new(caps, Implementation::new("wnk-harness", env!("CARGO_PKG_VERSION")))
    }
    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        Ok(self.elicit(request).await)
    }
    async fn on_progress(&self, note: ProgressNotificationParam, _: NotificationContext<RoleClient>) {
        self.progress(note.progress, note.total, note.message.as_deref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_an_object_or_the_one_field_of_a_form() {
        let one = |kind: &str| json!({"type":"object","properties":{"value":{"type":kind}}});
        assert_eq!(form(&one("string"), "42"), Some(json!({"value":"42"})));
        assert_eq!(form(&one("integer"), "42"), Some(json!({"value":42})));
        assert_eq!(form(&one("array"), r#"["one"]"#), Some(json!({"value":["one"]})));
        // The server says what is wrong with a value, and the user is not declined for.
        assert_eq!(form(&one("integer"), "many"), Some(json!({"value":"many"})));
        let two = json!({"type":"object","properties":{"city":{"type":"string"},"days":{"type":"integer"}}});
        let typed = json!({"city":"Taipei","days":0,"more":true});
        assert_eq!(form(&two, &typed.to_string()), Some(typed));
        assert_eq!(form(&two, "Taipei"), None);
    }
}
