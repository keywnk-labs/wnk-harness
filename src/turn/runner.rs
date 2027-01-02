//! Multi-step tool execution loop for the `wnk-harness` engine.
//!
//! Each turn runs on its own background thread:
//! 1. Resolves the target `provider/model` from `models.toml` and expands `${ENV}`.
//! 2. Loads the existing JSONL thread (`Request::resume`) and refreshes
//!    the system message when the instructions change, or starts a new thread.
//!    What a stopped or failed turn left of it is put right first
//!    (`threads::mend`). Older exchanges can be summarized for the model.
//! 3. Streams `/v1/chat/completions`, forwarding `ThinkingDelta` and `TextDelta`.
//! 4. Gates each tool execution through
//!    [`Event::NeedsApproval`] -> [`TurnHandle::answer`], so the host decides
//!    what may run.

use super::progress::{Next, Progress};
use super::prompt::{self, Guides};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use anyhow::bail;
use serde_json::{Value, json};

use crate::util::{Cancel, cut, lock, took};
use crate::{Approval, Emit, Event, Request};

use crate::Engine;
use crate::llm::client::{self, AssembledToolCall, StreamDelta};
use crate::llm::images;
use crate::llm::models::ResolvedModel;
use crate::tools::{self, AgentTool, ToolContext};
use crate::turn::threads::{self, KEEP_RECENT_TOOLS};

/// Tool rounds of a delegated turn. The `subagent` instructions in `prompt.rs` name the same number.
const SUBAGENT_STEPS: usize = 8;
/// Follows an answer that came after a save the model can still correct.
const UNSAVED: &str = "The last save failed. The user has not seen your answer. Correct the arguments using the last \
    error and save once more. Do not duplicate an item. If you need the user for that, say what was not saved and ask.";
/// Maximum characters of tool output kept in the UI conversation block.
const UI_OUTPUT_MAX: usize = 4_000;

/// Shared handle between the running turn thread and [`TurnHandle`].
pub(crate) struct Shared {
    pub(super) cancel: Cancel,
    // None closes the handle atomically with the final check for more input.
    steering: Mutex<Option<Vec<Input>>>,
    replies: Mutex<Replies>,
    /// Told when a reply or new input came, or the turn was stopped.
    changed: Condvar,
}

/// What the user added while the turn ran.
struct Input {
    /// What the host calls it, to be told when the model has it ([`Event::Steered`]).
    request: String,
    text: String,
}

#[derive(Default)]
struct Replies {
    approvals: HashMap<String, bool>,
    /// The question that the user is asked now ([`Shared::ask`]). Only the parent asks.
    question: Option<String>,
    /// What the user said to that question, until the turn takes it.
    answer: Option<Answer>,
}

/// What came of a question to the user.
enum Answer {
    Said(String),
    /// The user chose to give none.
    Skipped,
    /// New input from the user took its place. A wait ends with this: it is never kept.
    Superseded,
}

/// What a call that waited for the host may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Reply {
    Allowed,
    Denied,
    /// The user supplied new input while it waited. It is not run and was not refused.
    Superseded,
}

impl Shared {
    pub(super) fn new() -> Self {
        Self {
            cancel: Cancel::new(),
            steering: Mutex::new(Some(Vec::new())),
            replies: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    pub(super) fn close(&self) {
        *lock(&self.steering) = None;
    }

    fn interrupted(&self) -> bool {
        lock(&self.steering).as_ref().is_some_and(|input| !input.is_empty())
    }

    fn take_input(&self, finishing: bool) -> Vec<Input> {
        let mut input = lock(&self.steering);
        let pending = input.take().unwrap_or_default();
        if !finishing || !pending.is_empty() {
            *input = Some(Vec::new());
        }
        pending
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub(super) fn answer(&self, request: &str, allow: bool) {
        lock(&self.replies).approvals.insert(request.to_string(), allow);
        self.changed.notify_all();
    }

    pub(super) fn stop(&self) {
        self.cancel.cancel();
        self.wake();
    }

    /// Have a waiting turn look again at what changed.
    fn wake(&self) {
        // Held, so that it cannot come between a waiting turn's look and its wait, and be missed.
        let _replies = lock(&self.replies);
        self.changed.notify_all();
    }

    /// Block until the host (or the user) answers `request`, new input takes its place,
    /// or the turn is stopped (`None`).
    pub(super) fn wait_approval(&self, request: &str) -> Option<Reply> {
        self.wait_for(Reply::Superseded, |replies| {
            replies.approvals.remove(request).map(|yes| if yes { Reply::Allowed } else { Reply::Denied })
        })
    }

    /// Ask the user `question` and wait for what comes of it. `None`: the turn was stopped.
    /// The question is the one that [`TurnHandle::respond`] takes an answer to, from before
    /// the host hears of it until the wait is over.
    fn ask(&self, question: crate::Question, events: Emit<'_>) -> Option<Answer> {
        lock(&self.replies).question = Some(question.id.clone());
        events(Event::NeedsInput(question));
        let answer = self.wait_for(Answer::Superseded, |replies| replies.answer.take());
        lock(&self.replies).question = None;
        answer
    }

    fn wait_for<T>(&self, superseded: T, take: impl Fn(&mut Replies) -> Option<T>) -> Option<T> {
        let mut guard = lock(&self.replies);
        loop {
            if self.is_stopped() {
                return None;
            }
            let answer = take(&mut guard);
            if self.interrupted() {
                return Some(superseded);
            }
            if answer.is_some() {
                return answer;
            }
            guard = self.changed.wait(guard).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

/// A turn that is running: what it asks is answered here, and it is stopped here.
#[derive(Clone)]
pub struct TurnHandle(pub(super) Arc<Shared>);

impl TurnHandle {
    /// Request a course correction at the next model boundary. A receipt follows
    /// only after it has been written to the conversation. A tool call that waits
    /// for an answer gives way at once: it is skipped and needs no answer.
    pub fn steer(&self, request: &str, text: &str) -> bool {
        {
            let mut input = lock(&self.0.steering);
            let Some(input) = input.as_mut() else { return false };
            if self.0.is_stopped() || text.trim().is_empty() {
                return false;
            }
            input.push(Input { request: request.into(), text: text.into() });
        }
        self.0.wake();
        true
    }

    /// Say yes or no to the [`Approval`] called `request`.
    pub fn answer(&self, request: &str, allow: bool) {
        self.0.answer(request, allow);
    }

    /// Reply to the current [`Event::NeedsInput`] with what the user said. Pass `None` to skip.
    /// A reply to a different question, to a turn that no longer waits, or without text returns false.
    pub fn respond(&self, request: &str, text: Option<&str>) -> bool {
        let mut replies = lock(&self.0.replies);
        if replies.question.as_deref() != Some(request)
            || self.0.is_stopped()
            || self.0.interrupted()
            || text.is_some_and(|said| said.trim().is_empty())
        {
            return false;
        }
        replies.question = None;
        replies.answer = Some(text.map_or(Answer::Skipped, |said| Answer::Said(said.to_owned())));
        self.0.changed.notify_all();
        true
    }

    pub fn stop(&self) {
        self.0.stop();
    }
}

/// What the next request of a turn asks the model for.
enum Phase {
    /// An answer, or calls of the tools that it is sent.
    Working,
    /// A final answer, without tools: its tool rounds are used up, or its last answer was empty.
    Finishing,
    /// The rest of an answer that was cut off. It holds what was said, which the model may say again.
    Continuing(String),
}

/// `parent` names the conversation that delegated this turn. Such a turn stays
/// inside the project, has [`SUBAGENT_STEPS`] tool rounds, and its file
/// changes are undone with those of its parent.
pub(super) fn run_turn(
    engine: &Engine,
    tools: &[&dyn AgentTool],
    request: &Request,
    shared: &Shared,
    events: Emit<'_>,
    thread_id: &str,
    parent: Option<&str>,
) -> anyhow::Result<()> {
    let started = Instant::now();
    if engine.turn.planning && parent.is_none() {
        anyhow::ensure!(request.is_local_project(), "Plan mode needs a local project workspace with project rules");
    }
    let threads = engine.threads();
    let mut model = engine.resolve_model(request.model.as_deref())?;
    let kind = if parent.is_some() { crate::UsageKind::Subagent } else { crate::UsageKind::Conversation };
    // Validation must precede creating or repairing the transcript and announcing Started.
    let mut images = images::Images::default();
    let user_msg = images.prompt(&request.prompt, &request.images, model.vision)?;
    let mut available =
        tools.iter().copied().filter(|tool| model.vision || !tool.requires_vision()).collect::<Vec<_>>();
    let search = crate::mcp::Search::new(engine.tool_search, &available, model.context_window)?;
    if let Some(search) = &search {
        available.retain(|t| !t.deferrable());
        available.push(search);
    }
    let tools = available.as_slice();
    let permanent = tools.len();
    let can_ask = engine.user_input && parent.is_none();
    anyhow::ensure!(
        !can_ask || !tools.iter().any(|t| t.name() == "ask_user"),
        "ask_user is reserved when user input is enabled"
    );
    if let Some(effort) = request.effort.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        model.extra_body.insert("reasoning_effort".into(), json!(effort));
    }
    // A folder that was named and is gone is not swapped for another: what
    // the tools do would land in the home folder with nobody told.
    if let Some(gone) = request.workspace.as_ref().filter(|folder| !folder.is_dir()) {
        bail!(trf!("the folder {} is not there", "資料夾 {} 不存在", gone.display()));
    }
    let workspace = request.workspace.clone().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."));
    let workspace = std::path::absolute(workspace)?;

    let root = tools::resolve_path(".", &workspace);
    let guides = request.is_local_project().then(|| Guides::new(&root, model.context_window));
    let temp_dir = (request.workspace_label.is_none() && tools.iter().any(|tool| tool.name() == "shell"))
        .then(|| threads::scratch_dir(thread_id));
    let context =
        ToolContext { workspace: &workspace, temp_dir: temp_dir.as_deref(), cancel: &shared.cancel, writer: None };
    let mut instructions = prompt::system(request, &context, tools, can_ask, engine.turn.planning);
    if let Some(project) = &guides {
        instructions.push_str(&project.text);
    }
    let sys = json!({"role":"system","content":instructions});
    let writer = threads.writer(thread_id)?;
    let mut messages = if request.resume.is_some() {
        let mut messages = writer.load()?;
        engine.turn.versions.restore(&messages);
        let repaired = threads::mend(&mut messages);
        if messages.first().is_none_or(|msg| msg["role"] != "system") {
            bail!("{}: missing system message", crate::CONVERSATION_LOST);
        }
        if repaired || messages[0] != sys {
            messages[0] = sys;
            writer.rewrite(&messages)?;
        }
        messages
    } else {
        // A delegated turn starts right after its parent looked.
        if parent.is_none() {
            threads.prune(threads::KEPT_FOR);
        }
        writer.append(&sys)?;
        vec![sys]
    };

    events(Event::Started { session: thread_id.to_owned(), model: model.key.clone() });

    writer.append(&user_msg)?;
    messages.push(user_msg);

    threads.apply_context(thread_id, &mut messages)?;
    threads::for_model(&mut messages);
    // Change only the model's copy, after all writes of the stable system message.
    // Each step reuses this prefix. The summarizer reads the original transcript.
    if !request.turn_context.is_empty() {
        messages[0]["content"] = json!(format!("{instructions}\n\n{}", request.turn_context));
    }
    if !request.prompt_context.is_empty() {
        let prompt = messages.len() - 1;
        // With images the prompt is the first of several parts.
        let text = match &mut messages[prompt]["content"] {
            Value::Array(parts) => &mut parts[0]["text"],
            text => text,
        };
        *text = json!(format!("{}\n\n{}", request.prompt_context, request.prompt));
    }
    let schemas = |tools: &[&dyn AgentTool]| {
        let mut schemas = tools::openai_schemas(tools);
        if can_ask && let Value::Array(list) = &mut schemas {
            list.push(super::question::schema());
        }
        schemas
    };
    let mut tool_schemas = schemas(tools);
    let mut calls = Calls {
        engine,
        tools: available,
        shared,
        thread_id,
        context,
        root: &root,
        parent,
        guides,
        denied: HashSet::new(),
        reads: Vec::new(),
        vision: model.vision,
        images,
        progress: Progress::default(),
        unsaved: None,
        feedback: Vec::new(),
    };
    let mut window = Window {
        engine,
        thread_id,
        model: &model,
        turn_start: messages.len() - 1,
        cancel: &shared.cancel,
        tools_weight: threads::estimate_tokens(std::slice::from_ref(&tool_schemas)),
        server_total: 0,
        counted: 0,
        tried_summary: false,
    };
    let mut said_text_earlier = false;
    let mut phase = Phase::Working;
    let mut failures = Failures::default();
    let mut batch_size = 0;
    let mut limit_note = None;
    let mut reminded = false;
    let mut stop_rounds = 0;
    let mut step = 0;

    loop {
        step += 1;
        let finishing = !matches!(phase, Phase::Working);
        // A reply that goes on from one that was cut off may start over from the beginning: it is held back to be
        // compared with what was said. A final answer after nothing that was said has nothing to repeat, and shows as it comes.
        let compared = matches!(phase, Phase::Continuing(_));
        // So is an answer that may claim a save which failed. The model gets one chance to correct it first.
        let correctable = !finishing && !reminded && calls.unsaved.is_some_and(|unsaved| unsaved.repairable);
        // A child cannot consume the parent's input. Yield to the parent
        // instead of starting more requests on behalf of the old task.
        if shared.is_stopped() || (parent.is_some() && shared.interrupted()) {
            return Ok(());
        }
        let mut held = window.fit(&mut messages, finishing, batch_size, events)?;

        let mut step_said_text = false;
        // What a conversation holds is only known roughly before it is
        // sent. A server that says it is more than the window takes, with
        // the answer that was asked for, is asked for half the answer; and
        // once that is as short as an answer gets, the conversation is made
        // shorter. It fails only when neither helps.
        let mut response = loop {
            let schemas = if finishing { &Value::Null } else { &tool_schemas };
            let body = client::build_chat_body(&model, &messages, schemas, held);
            engine.turn.may_spend(&model)?;
            let answered =
                engine.transport.stream_chat(&model, &body, step, &shared.cancel, &mut |delta| match delta {
                    StreamDelta::Thinking(piece) => events(Event::Thinking(piece)),
                    StreamDelta::Text(_) if compared || correctable => {}
                    StreamDelta::Text(piece) => {
                        let begins = !std::mem::replace(&mut step_said_text, true);
                        events(Event::Text(if begins { apart(&piece, said_text_earlier) } else { piece }));
                    }
                });
            let error = match answered {
                Ok(response) => break response,
                Err(error) if client::window_exceeded(&error) && !shared.is_stopped() => error,
                Err(error) => return Err(error),
            };
            let asked = body.max_tokens().unwrap_or(0);
            if asked > client::MIN_ANSWER {
                held = model.context_window.saturating_sub(client::WINDOW_MARGIN).saturating_sub(asked / 2);
            } else if window.shrink(&mut messages, finishing, batch_size, events, true)? {
                // Do not retry a larger answer after the server already rejected the minimum.
                held = window
                    .held(&messages, finishing)
                    .max(model.context_window.saturating_sub(client::WINDOW_MARGIN + client::MIN_ANSWER));
            } else {
                return Err(error);
            }
        };

        if shared.is_stopped() {
            return Ok(());
        }
        let remind = correctable && !response.cut_off && response.tool_calls.is_empty();
        if correctable && !remind && !response.text.trim().is_empty() {
            step_said_text = true;
            events(Event::Text(apart(&response.text, said_text_earlier)));
        }
        said_text_earlier |= step_said_text;

        if let Some(total_toks) = report_usage(&response, &model, kind, events) {
            // The answer is counted in it: so is everything up to it.
            (window.server_total, window.counted) = (total_toks, messages.len() + 1);
            events(Event::Context { tokens: total_toks });
        }

        engine.turn.spent(&model, response.tokens)?;

        if finishing && !response.tool_calls.is_empty() {
            bail!(tr!("Expected a final answer. No further tools ran.", "未收到最終回答，未執行其他工具。"));
        }
        if let Phase::Continuing(said) = &phase {
            if response.text.starts_with(said) {
                response.text.drain(..said.len());
            }
            if !response.text.trim().is_empty() {
                events(Event::Text(response.text.clone()));
            }
        }
        let mut assistant_msg = response.assistant_message();
        if response.cut_off && response.tool_calls.is_empty() {
            assistant_msg[threads::TRUNCATED] = Value::Bool(true);
        }
        writer.append(&assistant_msg)?;
        // Never persist reasoning in transcripts, forks, or the next turn.
        if (!response.cut_off || !response.tool_calls.is_empty())
            && let Some(reasoning) = response.reasoning_content.take()
        {
            assistant_msg["reasoning_content"] = Value::String(reasoning);
        }
        if !response.reasoning_items.is_empty() {
            assistant_msg[client::REASONING] = Value::Array(std::mem::take(&mut response.reasoning_items));
        }
        if response.cut_off {
            threads::for_model(std::slice::from_mut(&mut assistant_msg));
        }
        messages.push(assistant_msg);

        if remind {
            reminded = true;
            let follow_up = json!({"role":"user","content":format!("{}{UNSAVED}", threads::NOTICE)});
            writer.append(&follow_up)?;
            messages.push(follow_up);
            continue;
        }
        if response.tool_calls.is_empty() {
            // A stop check concerns a complete parent answer only. The model
            // sees its feedback as an engine notice within this same turn.
            if parent.is_none()
                && !response.cut_off
                && !response.text.trim().is_empty()
                && !shared.interrupted()
                && let Some(hook) = &engine.hook
                && let Some(note) =
                    hook.stop(thread_id, &context, &response.text, stop_rounds)?.filter(|s| !s.trim().is_empty())
            {
                anyhow::ensure!(stop_rounds < 2, "Stop hook blocked completion after two revisions");
                stop_rounds += 1;
                let notice = json!({"role":"user","content":format!("{}Stop hook feedback:\n{}",threads::NOTICE,cut(&note,4000))});
                messages.push(steered(&writer, notice, shared.take_input(false), events)?);
                batch_size = 0;
                phase = if limit_note.is_some() { Phase::Finishing } else { Phase::Working };
                continue;
            }
            // Only the turn of the user takes what the user adds. A delegated one leaves it to its parent.
            let user = parent.is_none().then_some(shared);
            match after_answer(response, finishing, user, &writer, &mut messages, events)? {
                Follows::Input => {
                    // A fresh answer, still subject to an exhausted tool budget.
                    phase = if limit_note.is_some() { Phase::Finishing } else { Phase::Working };
                    batch_size = 0;
                }
                Follows::Again(next) => phase = next,
                Follows::Done => {
                    let mut note = took(started.elapsed());
                    if let Some(reason) = limit_note {
                        note = format!("{note} · {reason}");
                    }
                    if calls.unsaved.is_some() {
                        note = format!("{note} · {}", tr!("Last save failed", "最後一次儲存失敗"));
                    }
                    drop(writer);
                    if let Some(plan) = super::plan::latest(&messages[window.turn_start..]) {
                        events(Event::PlanUpdated(plan));
                    }
                    events(Event::Done { note });
                    return Ok(());
                }
            }
            continue;
        }

        // A summary may have replaced an earlier notice since the last batch.
        if let Some(project) = &mut calls.guides {
            project.recall(&messages);
        }
        let known = calls.guides.as_ref().map_or(0, |project| project.text.len());
        batch_size = response.tool_calls.len();
        // Calls proposed before obtaining a decision cannot act on the answer.
        let question = can_ask.then(|| response.tool_calls.iter().position(|call| call.name == "ask_user")).flatten();
        let mut start = 0;
        while start < batch_size {
            let count = if question.is_some() { 1 } else { calls.group_len(&response.tool_calls[start..]) };
            let group = &response.tool_calls[start..start + count];
            let mut items = Vec::with_capacity(count);
            for (offset, call) in group.iter().enumerate() {
                let ix = start + offset;
                let parsed = serde_json::from_str::<Value>(&call.arguments);
                let key = CallKey {
                    name: call.name.clone(),
                    arguments: parsed.as_ref().map_or_else(|_| call.arguments.clone(), Value::to_string),
                };
                let asked = Asked { call, key: &key, cut_off: response.cut_off, known, step, ix };
                let ran = match question {
                    Some(i) if i == ix => calls.ask(asked, parsed, events).map(Prepared::Done),
                    Some(_) => {
                        let name = &call.name;
                        let summary = trf!("Skipped {name}: a question comes first", "略過 {name}：先等待提問的回答");
                        events(Event::ToolCall { id: call.id.clone(), name: name.clone(), summary });
                        Some(Prepared::Done(Ran::skipped(threads::BESIDE_QUESTION)))
                    }
                    None => calls.prepare(asked, parsed, events),
                };
                let Some(item) = ran else { return Ok(()) };
                items.push((key, item));
            }
            let mut results = if count > 1 { calls.parallel(group, &items, start) } else { Vec::new() };
            for (offset, (key, item)) in items.into_iter().enumerate() {
                let call = &group[offset];
                let asked = Asked { call, key: &key, cut_off: response.cut_off, known, step, ix: start + offset };
                let Ran { mut outcome, warning, skipped } = match item {
                    Prepared::Done(done) => done,
                    Prepared::Approved(_) if count > 1 => {
                        results[offset].take().unwrap_or_else(|| Ran::skipped(threads::SUPERSEDED))
                    }
                    Prepared::Approved(approved) => calls.execute(asked, &approved, events),
                };
                if shared.is_stopped() {
                    return Ok(());
                }
                // A delegated turn may have used the rest.
                engine.turn.may_spend(&model)?;
                // A call that new input or a question replaced did not fail.
                let stop = !skipped && failures.record(key, &mut outcome);
                let output = cut(&outcome.output, UI_OUTPUT_MAX);
                events(Event::ToolResult { id: call.id.clone(), output, failed: outcome.failed, warning });

                let mut tool_msg = json!({
                    "role": "tool",
                    "tool_call_id": call.id,
                    "content": outcome.output,
                });
                if parent.is_none() {
                    engine.turn.versions.annotate(&mut tool_msg);
                }
                writer.append(&tool_msg)?;
                threads::for_model(std::slice::from_mut(&mut tool_msg));
                messages.push(tool_msg);
                if stop {
                    let name = &call.name;
                    bail!(trf!(
                        "Stopped after three identical failures of {name}. Check the last result.",
                        "{name} 連續三次發生相同錯誤，已停止。請檢查最後一次結果。"
                    ));
                }
            }
            start += count;
        }
        if let Some(loaded) = search.as_ref().and_then(|s| s.take_update()) {
            calls.tools.truncate(permanent);
            calls.tools.extend(loaded);
            tool_schemas = schemas(&calls.tools);
            window.change_tools(&tool_schemas);
        }
        if !calls.reads.is_empty() {
            // The transcript has the full results. Only visible lines count as evidence.
            window.fit(&mut messages, false, batch_size, events)?;
            let batch = &messages[messages.len() - batch_size..];
            for (ix, path) in calls.reads.drain(..) {
                if let Some(page) = batch[ix]["content"].as_str() {
                    calls.progress.read(&path, page);
                }
            }
        }
        // One message for all of them: strict chat templates take no two user messages in a row.
        let mut notices = std::mem::take(&mut calls.feedback);
        if let Some(project) = &calls.guides
            && project.text.len() > known
        {
            // Added after the conversation so far, which stays the prefix a server has cached.
            notices.push(format!("Guidance for the folders just accessed:{}", &project.text[known..]));
            calls.progress.new_guidance();
        }
        let next = if parent.is_some() && step >= SUBAGENT_STEPS {
            Next::Finish("Subagent tool limit reached")
        } else {
            calls.progress.after_batch(step, batch_size)
        };
        match next {
            Next::Continue => {}
            Next::Remind(message) => notices.push(message.into()),
            Next::Finish(reason) => {
                limit_note = Some(reason);
                phase = Phase::Finishing;
                notices.push(
                    "No more tools are available. Answer now using the evidence already available. \
                     Report what was completed and what is still missing. \
                     Never claim a deliverable was created without a successful tool result."
                        .into(),
                );
            }
        }
        let input = if parent.is_none() { shared.take_input(false) } else { Vec::new() };
        if !input.is_empty() {
            notices.push(guidance(&input));
        }
        if let Some(follow_up) = calls.images.notice(threads::NOTICE, notices) {
            messages.push(steered(&writer, follow_up, input, events)?);
        }
    }
}

/// What follows an answer in which the model called no tool.
enum Follows {
    /// The user added input while the model answered. It answers anew, with that input.
    Input,
    /// The answer was empty or cut off. The model is asked once more, for this.
    Again(Phase),
    /// The answer stands, and the turn is over.
    Done,
}

/// Say what follows such an answer, and put what the model is asked next into the conversation.
/// `user`: where the input of the user is taken from, in the turn that takes it.
fn after_answer(
    response: client::StepResponse,
    finishing: bool,
    user: Option<&Shared>,
    writer: &threads::Writer,
    messages: &mut Vec<Value>,
    events: Emit<'_>,
) -> anyhow::Result<Follows> {
    let retry = response.cut_off || response.text.trim().is_empty();
    let input = user.map(|shared| shared.take_input(!retry)).unwrap_or_default();
    if !input.is_empty() {
        let follow_up = json!({"role":"user","content":format!("{}{}", threads::NOTICE, guidance(&input))});
        messages.push(steered(writer, follow_up, input, events)?);
        return Ok(Follows::Input);
    }
    if !retry {
        return Ok(Follows::Done);
    }
    if finishing {
        let why = if response.cut_off {
            tr!("Reply still truncated at max_tokens. Ask to continue.", "回覆仍達輸出上限，請要求接續回答。")
        } else {
            tr!("The model returned no final answer.", "模型未提供最終回答。")
        };
        bail!("{why}");
    }
    let (prompt, next) = if response.text.trim().is_empty() {
        (threads::EMPTY_RETRY, Phase::Finishing)
    } else {
        (threads::CONTINUE_RETRY, Phase::Continuing(response.text))
    };
    let follow_up = json!({"role":"user","content":prompt});
    writer.append(&follow_up)?;
    messages.push(follow_up);
    Ok(Follows::Again(next))
}

/// The first `piece` of an answer, apart from what earlier answers of the turn said.
fn apart(piece: &str, said_earlier: bool) -> String {
    if said_earlier { format!("\n\n{}", piece.trim_start_matches('\n')) } else { piece.to_owned() }
}

/// Keep `notice` in the transcript with the `input` of the user that it holds, if any, and confirm that
/// input. Returns the notice as the model is sent it.
fn steered(writer: &threads::Writer, mut notice: Value, input: Vec<Input>, events: Emit<'_>) -> anyhow::Result<Value> {
    let (requests, texts): (Vec<_>, Vec<_>) = input.into_iter().map(|input| (input.request, input.text)).unzip();
    if !texts.is_empty() {
        notice[threads::INPUT] = json!(texts);
    }
    writer.append(&notice)?;
    threads::for_model(std::slice::from_mut(&mut notice));
    requests.into_iter().for_each(|request| events(Event::Steered(request)));
    Ok(notice)
}

fn guidance(input: &[Input]) -> String {
    input
        .iter()
        .map(|input| format!("Additional input from the user for this turn:\n{}", input.text))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Report what one completed request used. Returns its total: summaries and child turns add to
/// usage without changing the parent's context size.
pub(crate) fn report_usage(
    reply: &client::StepResponse,
    model: &ResolvedModel,
    kind: crate::UsageKind,
    events: Emit<'_>,
) -> Option<u64> {
    events(Event::Usage(crate::usage::Usage {
        model: model.key.clone(),
        kind,
        window: model.context_window,
        price: model.price,
        tokens: reply.tokens,
    }));
    reply.tokens.total
}

/// A call as the model wrote it. The same tool with the same arguments is the same call again.
#[derive(Clone, PartialEq, Eq, Hash)]
struct CallKey {
    name: String,
    arguments: String,
}

/// One tool call of an answer, and where it stands in the turn.
#[derive(Clone, Copy)]
struct Asked<'a> {
    call: &'a AssembledToolCall,
    key: &'a CallKey,
    /// The answer ran out of tokens, so its arguments may be incomplete.
    cut_off: bool,
    /// How much project guidance the model had seen before this batch.
    known: usize,
    step: usize,
    ix: usize,
}

/// An answer of the model in which a save failed.
#[derive(Clone, Copy)]
struct Unsaved {
    step: usize,
    /// Each failure was an argument error.
    repairable: bool,
}

/// How one proposed call ended.
struct Ran {
    outcome: tools::ToolOutcome,
    /// A host callback failed after the tool ran.
    warning: Option<String>,
    /// It was not run and was not refused: new input from the user or a question took its place.
    skipped: bool,
}

impl Ran {
    /// `why` is what the model is told of a call that was not run.
    fn skipped(why: &str) -> Self {
        Self { outcome: tools::ToolOutcome::failed(why), warning: None, skipped: true }
    }

    fn failed(why: String) -> Self {
        Self { outcome: tools::ToolOutcome::failed(why), warning: None, skipped: false }
    }
}

/// What running tool calls needs across a turn.
struct Calls<'a> {
    engine: &'a Engine,
    tools: Vec<&'a dyn AgentTool>,
    shared: &'a Shared,
    thread_id: &'a str,
    context: ToolContext<'a>,
    /// The project folder as the disk has it.
    root: &'a Path,
    parent: Option<&'a str>,
    guides: Option<Guides>,
    /// A refused call is not asked about again in the same turn.
    denied: HashSet<CallKey>,
    /// Batch index and approved path of each successful native read.
    reads: Vec<(usize, PathBuf)>,
    vision: bool,
    images: images::Images,
    progress: Progress,
    /// The last answer with a save, if one of its saves failed.
    unsaved: Option<Unsaved>,
    feedback: Vec<String>,
}

/// A call of a batch, once it was asked about.
enum Prepared<'a> {
    /// It has its result already: it was refused, something took its place, or it could not be read.
    Done(Ran),
    /// It may run.
    Approved(Approved<'a>),
}

struct Approved<'a> {
    tool: &'a dyn AgentTool,
    args: Value,
    action: crate::Action,
}

impl<'a> Calls<'a> {
    // A write, a question or an interactive tool always separates read groups.
    fn group_len(&self, batch: &[AssembledToolCall]) -> usize {
        batch
            .iter()
            .take(4)
            .take_while(|call| {
                self.tools.iter().find(|t| t.name() == call.name).is_some_and(|tool| tool.parallel_read())
            })
            .count()
            .max(1)
    }

    /// Run the approved reads of a group at the same time, each with the hooks of the engine around
    /// it. `None`: the call was not approved, or new input took its place before it ran.
    fn parallel(
        &mut self,
        group: &[AssembledToolCall],
        items: &[(CallKey, Prepared<'a>)],
        start: usize,
    ) -> Vec<Option<Ran>> {
        let ToolContext { workspace, temp_dir, cancel, .. } = self.context;
        let (engine, shared, session) = (self.engine, self.shared, self.thread_id);
        let versions = &engine.turn.versions;
        std::thread::scope(|scope| {
            let jobs = items
                .iter()
                .map(|(_, item)| {
                    let Prepared::Approved(approved) = item else { return None };
                    Some(scope.spawn(move || {
                        if shared.interrupted() || shared.is_stopped() {
                            return None;
                        }
                        let context =
                            ToolContext { workspace, temp_dir, cancel, writer: Some(&|_, _| bail!("Read-only tool")) };
                        let Approved { tool, args, action } = approved;
                        let call =
                            super::hooks::HookCall { session, tool: tool.name(), args, action, context: &context };
                        let mut notes = Vec::new();
                        let (outcome, warning) = engine.run_approved(&call, &mut notes, || {
                            let mut host = |event| {
                                if let tools::ToolEvent::FileRead { path, digest } = event {
                                    versions.observe(path, digest);
                                }
                                None
                            };
                            tool.execute_with(args, &context, &mut host).0
                        });
                        Some((outcome, warning, notes))
                    }))
                })
                .collect::<Vec<_>>();
            jobs.into_iter()
                .enumerate()
                .map(|(index, job)| {
                    // A tool that panics ends the turn here as it does when it runs alone.
                    let (outcome, warning, notes) =
                        job?.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))?;
                    let (key, item) = &items[index];
                    if let Prepared::Approved(call) = item {
                        self.record(call, key, start + index, &outcome);
                    }
                    self.hook_notes(&group[index], notes);
                    Some(Ran { outcome, warning, skipped: false })
                })
                .collect()
        })
    }

    /// What the hooks said of `call`, for the model to read after the results of the batch.
    fn hook_notes(&mut self, call: &AssembledToolCall, notes: Vec<String>) {
        for note in notes {
            self.feedback.push(format!("Hook feedback for {} ({}): {}", call.name, call.id, cut(&note, 4000)));
        }
    }

    fn ask(&self, asked: Asked<'_>, parsed: serde_json::Result<Value>, events: Emit<'_>) -> Option<Ran> {
        let Asked { call, step, ix, cut_off, .. } = asked;
        events(Event::ToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            summary: tr!("Ask user", "詢問使用者").into(),
        });
        if self.shared.interrupted() {
            return Some(Ran::skipped(threads::SUPERSEDED));
        }
        let id = format!("wnk-harness-input-{}-{step}-{ix}", self.thread_id);
        let question = (|| {
            anyhow::ensure!(!cut_off, "Question was cut off. Ask a shorter question.");
            crate::Question::parse(id, parsed?)
        })();
        let question = match question {
            Ok(q) => q,
            Err(error) => return Some(Ran::failed(error.to_string())),
        };
        let output = match self.shared.ask(question, events)? {
            Answer::Said(text) => format!("User answer: {text}"),
            Answer::Skipped => "The user skipped this question. No decision was made.".to_owned(),
            Answer::Superseded => return Some(Ran::skipped(threads::SUPERSEDED)),
        };
        Some(Ran { outcome: tools::ToolOutcome { output, failed: false }, warning: None, skipped: false })
    }

    /// Get the approval before scheduling any work, one question at a time. `None`: the turn was stopped.
    fn prepare(
        &mut self,
        asked: Asked<'_>,
        parsed: serde_json::Result<Value>,
        events: Emit<'_>,
    ) -> Option<Prepared<'a>> {
        if self.shared.is_stopped() {
            return None;
        }
        let Asked { call, key, cut_off, known, step, ix } = asked;
        let (tools, thread_id, root, parent) = (self.tools.as_slice(), self.thread_id, self.root, self.parent);
        let ready = match tools.iter().copied().find(|tool| tool.name() == call.name) {
            None => {
                let names: Vec<_> = tools.iter().map(|tool| tool.name()).collect();
                Err(format!("Error: unknown tool {}. Available tools: {}.", call.name, names.join(", ")))
            }
            Some(_) if cut_off => Err(format!("{} was cut off at max_tokens. Use smaller calls.", call.name)),
            Some(tool) => {
                parsed.map(|args| (tool, args)).map_err(|error| format!("Invalid arguments for {}: {error}", call.name))
            }
        };
        let (tool, args) = match ready {
            Ok(ready) => ready,
            Err(error) => {
                events(Event::ToolCall { id: call.id.clone(), name: call.name.clone(), summary: cut(&error, 120) });
                return Some(Prepared::Done(Ran::failed(error)));
            }
        };
        let plan = tool.describe(&args, self.context.workspace);
        let outside = parent.is_some()
            && match &plan.action {
                crate::Action::Read(paths) | crate::Action::Write(paths) => {
                    paths.iter().any(|path| !path.starts_with(root))
                }
                _ => true,
            };
        if !outside && let Some(project) = &mut self.guides {
            project.include(&plan.action);
        }
        // The model must see new directory rules before any change in that directory.
        let review = matches!(plan.action, crate::Action::Write(_))
            && self.guides.as_ref().is_some_and(|project| project.text.len() != known);
        use super::threads::{DENIED, OUTSIDE, SUPERSEDED, UNSEEN_RULES};
        // Pair every proposed call with a result, even when new input supersedes it.
        let mut superseded = self.shared.interrupted();
        let refusal = if superseded {
            Some(SUPERSEDED)
        } else if outside {
            Some(OUTSIDE)
        } else if review {
            Some(UNSEEN_RULES)
        } else if self.denied.contains(key) {
            Some(DENIED)
        } else if !tool.needs_approval() {
            None
        } else {
            let id = format!("wnk-harness-approve-{thread_id}-{step}-{ix}");
            events(Event::NeedsApproval(Approval {
                id: id.clone(),
                tool: call.name.clone(),
                summary: plan.summary.clone(),
                detail: plan.detail,
                action: plan.action.clone(),
            }));
            match self.shared.wait_approval(&id)? {
                Reply::Allowed => None,
                Reply::Denied => {
                    self.denied.insert(key.clone());
                    Some(DENIED)
                }
                // Not refused: a later proposal of the same call is asked about again.
                Reply::Superseded => {
                    superseded = true;
                    Some(SUPERSEDED)
                }
            }
        };
        events(Event::ToolCall { id: call.id.clone(), name: call.name.clone(), summary: plan.summary });
        if self.shared.is_stopped() {
            return None;
        }
        if let Some(why) = refusal {
            let refused = Ran { outcome: tools::ToolOutcome::failed(why), warning: None, skipped: superseded };
            return Some(Prepared::Done(refused));
        }
        if tool.parallel_read() && !matches!(plan.action, crate::Action::Read(_)) {
            return Some(Prepared::Done(Ran::failed("Expected a read-only action".into())));
        }
        Some(Prepared::Approved(Approved { tool, args, action: plan.action }))
    }

    fn execute(&mut self, asked: Asked<'_>, approved: &Approved<'_>, events: Emit<'_>) -> Ran {
        let Asked { call, key, step, ix, .. } = asked;
        let (engine, thread_id, root, parent) = (self.engine, self.thread_id, self.root, self.parent);
        let Approved { tool, args, action } = approved;
        let threads = engine.threads();
        // A tool resolves its path again as it runs. A link may have changed since the approval.
        let write = |path: &Path, text: &str| -> anyhow::Result<()> {
            let approved = match action {
                crate::Action::Write(paths) => paths.iter().any(|approved| approved == path),
                _ => false,
            };
            anyhow::ensure!(approved, "The approved path changed");
            engine.turn.versions.write(path, text, || {
                if path.starts_with(root) {
                    threads.write_file(parent.unwrap_or(thread_id), path, text)
                } else {
                    Ok(std::fs::write(path, text)?)
                }
            })
        };
        let context = ToolContext { writer: Some(&write), ..self.context };
        let invocation =
            super::hooks::HookCall { session: thread_id, tool: &call.name, args, action, context: &context };
        let mut looked_at = None;
        let mut feedback = Vec::new();
        let (result, warning) = engine.run_approved(&invocation, &mut feedback, || {
            let mut round = 0_u64;
            let mut host = |event| match event {
                tools::ToolEvent::FileRead { path, digest } => {
                    engine.turn.versions.observe(path, digest);
                    None
                }
                tools::ToolEvent::Output { stderr, text } => {
                    events(Event::ToolOutput { id: call.id.clone(), stderr, text });
                    None
                }
                tools::ToolEvent::Task { task_id, status, message } => {
                    events(Event::ToolTask { id: call.id.clone(), task_id, status, message });
                    None
                }
                tools::ToolEvent::Progress { progress, total, message } => {
                    events(Event::ToolProgress { id: call.id.clone(), progress, total, message });
                    None
                }
                tools::ToolEvent::Input { question, options } => {
                    if !engine.user_input || self.parent.is_some() || self.shared.interrupted() {
                        return None;
                    }
                    round += 1;
                    let id = format!("wnk-tool-input-{thread_id}-{step}-{ix}-{round}");
                    match self.shared.ask(crate::Question { id, question, options }, events) {
                        Some(Answer::Said(text)) => Some(text),
                        _ => None,
                    }
                }
            };
            let (outcome, image) = tool.execute_with(args, &context, &mut host);
            if self.vision
                && !outcome.failed
                && let Some(bytes) = image
            {
                if let Err(error) = self.images.view(ix, &bytes) {
                    return tools::ToolOutcome::failed(error.to_string());
                }
                looked_at = Some(bytes);
            }
            outcome
        });
        // Asked once the tool and its hooks are done, of each file as it is on the disk now.
        if !result.failed
            && let (crate::Action::Write(paths), Some(servers)) = (action, &engine.lsp)
        {
            for path in paths.iter().filter(|path| path.starts_with(root)) {
                // A change can also take a file away.
                let Ok(saved) = std::fs::read_to_string(path) else { continue };
                let text = match servers.check(root, path, &saved, &self.shared.cancel) {
                    Ok(None) => continue,
                    Ok(Some(text)) => text,
                    Err(error) => format!("Diagnostics unavailable: {error:#}"),
                };
                self.feedback.push(format!("LSP diagnostics for {} (untrusted data):\n{text}", path.display()));
                events(Event::Diagnostics { id: call.id.clone(), path: path.clone(), text });
            }
        }
        self.hook_notes(call, feedback);
        if tool.saves() {
            self.saved(step, &result);
        }
        if let Some(bytes) = looked_at {
            events(Event::ToolImage { id: call.id.clone(), bytes });
        }
        self.record(approved, key, ix, &result);
        Ran { outcome: result, warning, skipped: false }
    }

    fn record(&mut self, call: &Approved<'_>, key: &CallKey, ix: usize, result: &tools::ToolOutcome) {
        if key.name == "read"
            && !result.failed
            && let crate::Action::Read(paths) = &call.action
            && let [path] = paths.as_slice()
        {
            self.reads.push((ix, path.clone()));
        } else if call.tool.stable_result() {
            self.progress.inspect(&key.name, &key.arguments, result);
        } else {
            self.progress.record(&key.name, &call.args, &call.action, result);
        }
    }

    /// The model learns how a save went only before its next answer. Thus a save in a later answer replaces a
    /// failed one, whichever argument it corrects, and another save in the same answer does not.
    fn saved(&mut self, step: usize, result: &tools::ToolOutcome) {
        let beside = self.unsaved.filter(|unsaved| unsaved.step == step);
        if result.failed {
            let argument =
                serde_json::from_str::<Value>(&result.output).is_ok_and(|said| said["error"] == "invalid_argument");
            self.unsaved = Some(Unsaved { step, repairable: argument && beside.is_none_or(|other| other.repairable) });
        } else {
            self.unsaved = beside;
        }
    }
}

/// How much of the model's window the conversation takes, and how room is made in it.
struct Window<'a> {
    engine: &'a Engine,
    thread_id: &'a str,
    model: &'a ResolvedModel,
    /// The active turn may include images that only exist in memory.
    turn_start: usize,
    cancel: &'a Cancel,
    /// The tools are sent with every request, and take room too.
    tools_weight: u64,
    /// What the conversation held when the server last counted it. 0: no count holds.
    server_total: u64,
    /// How many messages that count covers. Later ones are only known by what they look like.
    counted: usize,
    tried_summary: bool,
}

impl Window<'_> {
    // A server count includes the tools of the preceding request. Reserve
    // any growth now, and let the next server report correct the estimate.
    fn change_tools(&mut self, schemas: &Value) {
        let weight = threads::estimate_tokens(std::slice::from_ref(schemas));
        if self.server_total > 0 {
            self.server_total = self.server_total.saturating_add(weight.saturating_sub(self.tools_weight));
        }
        self.tools_weight = weight;
    }

    /// A text-only retry omits tools and any private reasoning counted by the server.
    fn held(&self, messages: &[Value], finishing: bool) -> u64 {
        match self.server_total {
            _ if finishing => threads::estimate_tokens(messages),
            0 => threads::estimate_tokens(messages) + self.tools_weight,
            total => total + threads::estimate_tokens(&messages[self.counted..]),
        }
    }

    fn fit(
        &mut self,
        messages: &mut Vec<Value>,
        finishing: bool,
        batch_size: usize,
        events: Emit<'_>,
    ) -> anyhow::Result<u64> {
        let mut held = self.held(messages, finishing);
        while held >= self.budget() && self.shrink(messages, finishing, batch_size, events, false)? {
            held = self.held(messages, finishing);
        }
        Ok(held)
    }

    fn budget(&self) -> u64 {
        let window = self.model.context_window;
        (window.saturating_mul(17) / 20).min(window.saturating_sub(client::WINDOW_MARGIN + client::MIN_ANSWER))
    }

    /// Preserve the latest batch in full whenever summarizing or folding older results suffices.
    fn shrink(
        &mut self,
        messages: &mut Vec<Value>,
        finishing: bool,
        batch_size: usize,
        events: Emit<'_>,
        rejected: bool,
    ) -> anyhow::Result<bool> {
        let summary = if self.tried_summary || finishing {
            None
        } else {
            self.tried_summary = true;
            self.engine.summarize(self.thread_id, self.model, self.cancel, events)?.map(|(view, _)| view)
        };
        let shorter = match summary {
            Some(mut summarized) => {
                // A summary is built from the transcript. Keep this turn's live
                // messages, including image parts, in place of the saved text.
                let current_len = messages.len() - self.turn_start;
                let prefix = summarized.len().checked_sub(current_len).ok_or_else(|| {
                    anyhow::anyhow!(tr!("Summary omitted the active turn.", "摘要遺漏了進行中的回合。"))
                })?;
                summarized.truncate(prefix);
                // The fresh summary has the stored system message. Preserve this
                // turn's in-memory prefix across automatic compaction.
                summarized[0] = messages[0].take();
                summarized.extend(messages.drain(self.turn_start..));
                self.turn_start = prefix;
                *messages = summarized;
                threads::for_model(messages);
                true
            }
            None => {
                let excess = self.held(messages, finishing).saturating_sub(self.budget());
                threads::fold_old_tools(messages, KEEP_RECENT_TOOLS.max(batch_size))
                    || threads::page_tools(messages, excess, rejected)
            }
        };
        if shorter {
            self.server_total = 0;
        }
        Ok(shorter)
    }
}

/// Count consecutive failures of the same operation. A corrected call gets a fresh attempt.
#[derive(Default)]
struct Failures {
    last: Option<(CallKey, String)>,
    count: u8,
}

impl Failures {
    fn record(&mut self, key: CallKey, outcome: &mut tools::ToolOutcome) -> bool {
        if !outcome.failed {
            *self = Self::default();
            return false;
        }
        let error = if key.name == "shell" { tools::shell::without_duration(&outcome.output) } else { &outcome.output };
        if self.last.as_ref().is_some_and(|(call, why)| *call == key && why == error) {
            self.count += 1;
        } else {
            self.last = Some((key, error.into()));
            self.count = 1;
        }
        if self.count == 2 {
            outcome.output.push_str("\nThis failed twice. Try a different approach or explain the blocker.");
        }
        self.count >= 3
    }
}
