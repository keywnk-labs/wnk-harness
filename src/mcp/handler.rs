//! Requests from a server are scoped to the active approved call.
use super::{Authorized, Error, client::Notice};
use crate::{
    tools::ToolEvent,
    util::{cut, lock},
};
use rmcp::{ClientHandler, ErrorData, RoleClient, model::*, service::RequestContext};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};
use tokio::sync::{oneshot, watch};

/// The most of a question of a server that a host is shown.
const QUESTION_MAX: usize = 4096;

pub(super) struct Handler {
    plan: Arc<Authorized>,
    pub manifests: Mutex<std::collections::HashMap<String, Arc<Skill>>>,
    current: Mutex<Option<mpsc::Sender<Notice>>>,
    waiting: watch::Sender<usize>,
}

impl Handler {
    pub fn new(plan: Arc<Authorized>) -> Self {
        Self { plan, manifests: Mutex::default(), current: Mutex::default(), waiting: watch::channel(0).0 }
    }
    pub fn observe<T>(self: &Arc<Self>, inner: T) -> Observed<T> {
        Observed { inner, handler: self.clone(), token: None, last: None }
    }

    pub fn progress(&self, progress: f64, total: Option<f64>, message: Option<&str>) {
        if let Some(sender) = lock(&self.current).as_ref() {
            let message = message.map(|s| cut(&self.plan.secrets.clean(s), 300).replace(char::is_control, " "));
            let _ = sender.send(Notice::Update(ToolEvent::Progress { progress, total, message }));
        }
    }

    pub fn task(&self, task: &Task) {
        if let Some(sender) = lock(&self.current).as_ref() {
            let clean = |s: &str| cut(&self.plan.secrets.clean(s), 300).replace(char::is_control, " ");
            let status = json!(task.status).as_str().unwrap_or("unknown").to_owned();
            let event = ToolEvent::Task {
                task_id: clean(&task.task_id),
                status,
                message: task.status_message.as_deref().map(clean),
            };
            let _ = sender.send(Notice::Update(event));
        }
    }

    pub fn begin(&self, sender: mpsc::Sender<Notice>) {
        *lock(&self.current) = Some(sender);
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
        let sender = lock(&self.current).clone()?;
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
}

use rmcp::{
    service::{RxJsonRpcMessage, TxJsonRpcMessage},
    transport::Transport,
};

/// Observe the actual SDK-assigned token. The SDK replaces caller-provided tokens
/// for each outgoing request, including continuations of an input request.
pub(super) struct Observed<T> {
    inner: T,
    handler: Arc<Handler>,
    token: Option<ProgressToken>,
    last: Option<f64>,
}

impl<T: Transport<RoleClient>> Transport<RoleClient> for Observed<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        if let JsonRpcMessage::Request(req) = &item {
            self.token = req.request.get_meta().get_progress_token();
            self.last = None;
        }
        self.inner.send(item)
    }
    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        let item = self.inner.receive().await?;
        if let JsonRpcMessage::Notification(note) = &item
            && let ServerNotification::ProgressNotification(note) = &note.notification
        {
            let p = &note.params;
            if self.token.as_ref() == Some(&p.progress_token) && self.last.is_none_or(|old| p.progress > old) {
                self.last = Some(p.progress);
                self.handler.progress(p.progress, p.total, p.message.as_deref());
            }
        }
        Some(item)
    }
    async fn close(&mut self) -> Result<(), Self::Error> {
        self.inner.close().await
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
