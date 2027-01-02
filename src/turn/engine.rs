//! What a host holds of the agent: where its files are, its tools, how it
//! reaches a server. A turn itself is run by [`crate::turn::runner`], on a
//! thread of its own.

use std::path::Path;
use std::sync::Arc;

use crate::llm::client::{HttpTransport, Transport};
use crate::llm::discovery::{Catalog, Metadata};
use crate::llm::models::{self, Endpoint, ModelChoice, ModelsStore, ResolvedModel};
use crate::tools::shell::{ShellRunner, StdShell};
use crate::tools::{AgentTool, core_tools};
use crate::turn::runner::{self, Shared, TurnHandle};
use crate::turn::threads::ThreadStore;
use crate::{Event, Request, Sink};

/// What holds for one turn, its summaries and the work it delegates, and for nothing else the
/// engine does. A turn has a copy of the engine of its own and sets this there: everything
/// outside of it is what the host configured.
#[derive(Clone, Default)]
pub(crate) struct Scope {
    /// `models.toml` as it was when the turn started: one configuration for all its requests.
    models: Option<Arc<models::ModelsBook>>,
    /// The routing of that file. `None` also for a turn whose model the user named: that turn
    /// and its helpers stay with that model.
    routing: Option<models::Routing>,
    /// What the turn and its children read of each file: a write to one that changed since is refused.
    pub(super) versions: Arc<super::versions::Versions>,
    /// The turn only looks, and proposes a plan.
    pub(super) planning: bool,
    /// What the turn may still cost.
    budget: Option<Arc<crate::usage::Budget>>,
}

impl Scope {
    /// Whether a request to `model`, or a tool, may start within the budget of the turn.
    pub(super) fn may_spend(&self, model: &ResolvedModel) -> anyhow::Result<()> {
        self.budget.as_ref().map_or(Ok(()), |budget| budget.open(model))
    }

    /// Take what a request to `model` used from the budget of the turn.
    pub(super) fn spent(&self, model: &ResolvedModel, tokens: crate::usage::Tokens) -> anyhow::Result<()> {
        self.budget.as_ref().map_or(Ok(()), |budget| budget.charge(model, tokens))
    }
}

/// The agent: its models, its threads, its tools, and how it reaches a server.
#[derive(Clone)]
pub struct Engine {
    pub(crate) models: ModelsStore,
    catalog: Arc<Catalog>,
    pub(super) turn: Scope,
    /// The most a turn may cost, in the units of [`Tokens::cost`](crate::usage::Tokens::cost).
    budget: Option<u128>,
    threads: ThreadStore,
    pub(super) tools: Arc<Vec<Box<dyn AgentTool>>>,
    native: bool,
    pub(super) subagent_edits: bool,
    pub(super) user_input: bool,
    pub(super) tool_search: crate::mcp::ToolSearch,
    pub(crate) transport: Arc<dyn Transport>,
    pub(super) lsp: Option<Arc<crate::lsp::Servers>>,
    pub(super) hook: Option<Arc<dyn super::hooks::ToolHook>>,
}

impl Engine {
    /// With everything in one folder: `models.toml`, and `threads/`.
    pub fn in_folder(home: impl AsRef<Path>) -> Self {
        let home = home.as_ref();
        Self::new(ModelsStore::at(home.join(models::FILE)), ThreadStore::at(home.join("threads")))
    }

    /// With the core tools, [`StdShell`], and plain HTTP: the models
    /// and the threads where the host says.
    pub fn new(models: ModelsStore, threads: ThreadStore) -> Self {
        Self {
            models,
            catalog: Default::default(),
            turn: Scope::default(),
            budget: None,
            threads,
            tools: Arc::new(core_tools(Arc::new(StdShell))),
            transport: Arc::new(HttpTransport),
            hook: None,
            lsp: None,
            native: true,
            subagent_edits: false,
            user_input: false,
            tool_search: crate::mcp::ToolSearch::default(),
        }
    }

    /// The core tools, with commands run the way of the host.
    pub fn with_shell(mut self, shell: Arc<dyn ShellRunner>) -> Self {
        self.tools = Arc::new(core_tools(shell));
        self.native = true;
        self
    }

    /// These tools instead of the core ones.
    pub fn with_tools(mut self, tools: Vec<Box<dyn AgentTool>>) -> Self {
        self.tools = Arc::new(tools);
        self.native = false;
        self
    }

    /// Use the native project readers only. A native child can still inspect
    /// the project but inherits the same tools and cannot request edits.
    pub fn with_project_readers(mut self) -> Self {
        self.tools = Arc::new(crate::tools::project_readers());
        self.native = true;
        self.subagent_edits = false;
        self
    }

    /// Permit the model to request edit-mode delegation. Both delegation and
    /// each file operation still pass through the host's approval flow.
    pub fn with_subagent_edits(mut self, enabled: bool) -> Self {
        self.subagent_edits = enabled;
        self
    }

    /// Select when to defer MCP tools behind the local `search_tools` index.
    /// The default is [`crate::mcp::ToolSearch::Auto`].
    pub fn with_tool_search(mut self, mode: crate::mcp::ToolSearch) -> Self {
        self.tool_search = mode;
        self
    }

    /// Offer the main model `ask_user`. Each [`Event::NeedsInput`] requires a
    /// [`TurnHandle::respond`] from the host, even if all tools are allowed.
    pub fn with_user_input(mut self, enabled: bool) -> Self {
        self.user_input = enabled;
        self
    }

    /// Stop a turn once its requests cost `max`, with those of its summaries and of the work it
    /// delegates. `max` is in the units of [`Tokens::cost`](crate::usage::Tokens::cost)
    /// ([`COST_PER_DOLLAR`](crate::usage::COST_PER_DOLLAR) of them to the dollar). Such a turn
    /// fails at a model without a price, or a server that does not count what it used.
    pub fn with_budget(mut self, max: Option<u128>) -> Self {
        self.budget = max;
        self
    }

    /// Check approved project writes with trusted stdio language servers.
    pub fn with_lsp(mut self, servers: crate::lsp::Servers) -> Self {
        self.lsp = Some(Arc::new(servers));
        self
    }

    /// Install trusted host callbacks for approved tool operations.
    pub fn with_hook(mut self, hook: impl super::hooks::ToolHook + 'static) -> Self {
        self.hook = Some(Arc::new(hook));
        self
    }

    /// Another way to a server (tests give a scripted one).
    pub fn with_transport(mut self, transport: Arc<dyn Transport>) -> Self {
        self.transport = transport;
        self
    }

    /// Inspect or fork saved conversations without contacting the model.
    pub fn threads(&self) -> &ThreadStore {
        &self.threads
    }

    pub fn models_store(&self) -> &ModelsStore {
        &self.models
    }

    /// Names reserved by the active tool set, for hosts that add tools dynamically.
    pub fn tool_names(&self) -> impl Iterator<Item = &str> {
        self.tools
            .iter()
            .map(|tool| tool.name())
            .chain(self.native.then_some("subagent"))
            .chain(self.user_input.then_some("ask_user"))
            .chain((self.tool_search != crate::mcp::ToolSearch::Off).then_some("search_tools"))
    }

    /// Whether `models.toml` makes sense and lists a model. Asks no server.
    pub fn is_ready(&self) -> bool {
        self.models.load().is_ok_and(|book| book.has_models())
    }

    /// Ask every provider what it serves. `Ok`: what to show of it
    /// (`2 models · connected`); `Err`: why no turn can run.
    pub fn check(&self) -> Result<String, String> {
        self.check_model(None)
    }

    /// Check the selected model. Other providers can be offline.
    pub fn check_model(&self, wanted: Option<&str>) -> Result<String, String> {
        let book = self.models.load()?;
        if !book.has_models() {
            let file = self.models.path().display();
            return Err(trf!("No models configured in {file} yet.", "{file} 中尚未設定任何模型。"));
        }
        let Some((selected, _, model)) = book.find_spec(wanted) else {
            let name = wanted.unwrap_or_default();
            return Err(trf!("Unknown model: {name}", "未知的模型：{name}"));
        };
        let id = model.id.as_str();
        // Every provider is asked: one that does not answer takes nothing
        // from the others, and a model none of them serves is said. All
        // are asked at once: one that is not there is waited for as long
        // as it takes to give up on it, not that long for each of them.
        let env = |name: &str| std::env::var(name).ok();
        let transport = self.transport.as_ref();
        let ask = |provider: &models::ProviderSpec| {
            let Endpoint { base_url, api_key, headers } = provider.endpoint(&env);
            transport.probe_models(&base_url, api_key.as_deref(), &headers)
        };
        let answers: Vec<Result<Vec<Metadata>, String>> = std::thread::scope(|scope| {
            let asked: Vec<_> = book.providers.values().map(|provider| scope.spawn(|| ask(provider))).collect();
            asked
                .into_iter()
                .map(|answer| answer.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
                .collect()
        });
        let (mut unreachable, mut unserved) = (Vec::new(), Vec::new());
        let mut connected = 0;
        for ((provider_id, provider), answer) in book.providers.iter().zip(answers) {
            match answer {
                Ok(served) => {
                    self.catalog.save(provider_id, provider.endpoint(&env), served.clone());
                    connected += provider.models.len();
                    if provider_id == selected && !served.iter().any(|name| name.id == id) {
                        let offered = served.iter().take(5).map(|item| item.id.as_str()).collect::<Vec<_>>().join(", ");
                        return Err(trf!(
                            "Model {selected}/{id} unavailable. Models reported: [{offered}]",
                            "無法使用模型 {selected}/{id}。伺服器提供的模型：[{offered}]"
                        ));
                    }
                    let missing = provider.models.iter().map(|model| model.id.as_str());
                    let missing = missing.filter(|id| !served.iter().any(|served| served.id == *id));
                    unserved.extend(missing.map(|id| format!("{provider_id}/{id}")));
                }
                Err(why) => unreachable.push((provider_id.clone(), why)),
            }
        }
        if let Some((provider_id, why)) = unreachable.iter().find(|(name, _)| name == selected) {
            return Err(trf!(
                "Provider \"{provider_id}\" unreachable: {why}",
                "供應商「{provider_id}」無法連線：{why}"
            ));
        }
        let mut status = match connected - unserved.len() {
            1 => tr!("1 model · connected", "1 個模型 · 已連線").to_string(),
            n => trf!("{n} models · connected", "{n} 個模型 · 已連線"),
        };
        if !unreachable.is_empty() {
            let names = unreachable.iter().map(|(id, _)| id.as_str()).collect::<Vec<_>>().join(", ");
            status = trf!("{status} · unreachable: {names}", "{status} · 無法連線：{names}");
        }
        if !unserved.is_empty() {
            let names = unserved.join(", ");
            status = trf!("{status} · not served: {names}", "{status} · 伺服器未提供：{names}");
        }
        Ok(status)
    }

    /// Start a turn on a thread of its own. What happens goes to `events`;
    /// the last of them is [`Event::Done`] or [`Event::Failed`], unless the
    /// turn was stopped: then nothing more is said.
    pub fn start(&self, request: Request, events: Sink) -> TurnHandle {
        self.start_with(request, Vec::new(), events)
    }

    /// Plan a local task using native project readers and a pending-only
    /// `update_plan`. No hooks, shell, edits or external tools run. Approve
    /// individual reads as usual. Only start a normal turn after user review.
    pub fn start_plan(&self, request: Request, events: Sink) -> TurnHandle {
        self.start_plan_with_skills(request, Vec::new(), events)
    }

    pub(crate) fn start_plan_with_skills(
        &self,
        request: Request,
        mut readers: Vec<Box<dyn AgentTool>>,
        events: Sink,
    ) -> TurnHandle {
        let mut engine = self.clone().with_project_readers();
        engine.turn.planning = true;
        engine.hook = None;
        readers.push(Box::new(super::plan::UpdatePlan::Proposal));
        engine.start_with(request, readers, events)
    }

    /// [`start`](Self::start), with the tools `more` besides its own for
    /// this turn: what a host has for one conversation and not another
    /// (what was said in it before, to be looked up).
    pub fn start_with(&self, request: Request, more: Vec<Box<dyn AgentTool>>, events: Sink) -> TurnHandle {
        let shared = Arc::new(Shared::new());
        let turn_shared = shared.clone();
        let engine = self.clone();
        std::thread::spawn(move || {
            let id = request.resume.clone().unwrap_or_else(super::threads::new_thread_id);
            // A custom transport or a delegated turn can still produce a delta after stop.
            let mut events = events;
            let active = turn_shared.clone();
            let sink: std::sync::Mutex<Sink> = std::sync::Mutex::new(Box::new(move |event| {
                if !active.is_stopped() {
                    events(event);
                }
            }));
            let mut emit = |event| crate::util::lock(&sink)(event);
            let mut request = request;
            let named = request.model.as_deref().is_some_and(|name| !name.trim().is_empty());
            let engine = match engine.for_turn(named) {
                Ok(engine) => engine,
                Err(error) => {
                    turn_shared.close();
                    emit(Event::Failed(error));
                    return;
                }
            };
            if let Some(route) = engine.routing() {
                request.model = route.for_turn(&request).map(str::to_owned);
            }
            let subagent = super::subagent::Subagent {
                engine: &engine,
                parent: &id,
                model: request.model.as_deref(),
                effort: request.effort.as_deref(),
                shared: &turn_shared,
                events: &sink,
                count: Default::default(),
            };
            let mut tools: Vec<&dyn AgentTool> = engine
                .tools
                .iter()
                .filter(|tool| tool.name() != "repo_map" || request.is_local_project())
                .chain(&more)
                .map(|tool| tool.as_ref())
                .collect();
            if engine.native && request.is_local_project() {
                tools.push(&subagent);
            }
            if let Err(error) = runner::run_turn(&engine, &tools, &request, &turn_shared, &mut emit, &id, None)
                && !turn_shared.is_stopped()
            {
                turn_shared.close();
                emit(Event::Failed(format!("{error:#}")));
            }
        });
        TurnHandle(shared)
    }

    /// A copy of the engine for one turn, or for one command that asks a model, with `models.toml`
    /// as it is now. `named`: the user named the model, which switches the routing off.
    pub(super) fn for_turn(&self, named: bool) -> Result<Self, String> {
        let book = self.models.load()?;
        let mut engine = self.clone();
        engine.turn.versions = Arc::default();
        engine.turn.budget = self.budget.map(|max| Arc::new(crate::usage::Budget::new(max)));
        engine.turn.routing = book.routing.clone().filter(|_| !named);
        engine.turn.models = Some(Arc::new(book));
        Ok(engine)
    }

    pub(super) fn routing(&self) -> Option<&models::Routing> {
        self.turn.routing.as_ref()
    }

    /// How many tokens a conversation with `model` (`None`: the default one) can hold.
    pub fn context_window(&self, model: Option<&str>) -> Option<u64> {
        self.discovered(model, false).ok()?.find_spec(model)?.2.context_window
    }

    /// The models that can be asked for, in the order of `models.toml`.
    pub fn choices(&self) -> Vec<ModelChoice> {
        self.discovered(None, false).map(|book| book.choices()).unwrap_or_default()
    }

    /// `models.toml` is read for each turn, so a change counts at once.
    pub(crate) fn resolve_model(&self, wanted: Option<&str>) -> anyhow::Result<ResolvedModel> {
        let book = self.discovered(wanted, true).map_err(anyhow::Error::msg)?;
        book.resolve(wanted, &|name| std::env::var(name).ok())
    }

    /// `models.toml` with what the providers said of their deployments laid over it. `fetch`: the
    /// provider of `wanted` is asked first if its answer is old or it gave none. Blocking then.
    pub fn discovered(&self, wanted: Option<&str>, fetch: bool) -> Result<models::ModelsBook, String> {
        let mut book = match &self.turn.models {
            Some(book) => book.as_ref().clone(),
            None => self.models.load()?,
        };
        let selected = book.find_spec(wanted).map(|(name, _, _)| name.to_owned());
        for (name, provider) in &mut book.providers {
            let endpoint = provider.endpoint(&|key| std::env::var(key).ok());
            if fetch && selected.as_ref() == Some(name) && self.catalog.is_due(name, &endpoint) {
                let Endpoint { base_url, api_key, headers } = &endpoint;
                match self.transport.probe_models(base_url, api_key.as_deref(), headers) {
                    Ok(models) => self.catalog.save(name, endpoint.clone(), models),
                    Err(_) => self.catalog.missed(name, endpoint.clone()),
                }
            }
            self.catalog.apply(name, provider, &endpoint);
        }
        Ok(book)
    }

    /// Let go of the thread `session`: nobody goes on with it.
    pub fn forget(&self, session: &str) {
        self.threads.remove(session);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    mod images;
    mod saves;

    use std::collections::VecDeque;
    use std::sync::{Mutex, mpsc};
    use std::time::Duration;

    use serde_json::{Value, json};

    use super::*;
    use crate::llm::client::{ChatBody, StepResponse, StreamDelta, StreamParser};
    use crate::turn::threads;
    use crate::{Action, Cancel};

    /// Deterministic scripted SSE transport that feeds raw SSE lines through
    /// the real [`StreamParser`] without opening OS network sockets.
    pub(crate) struct ScriptedTransport {
        streams: Mutex<VecDeque<String>>,
        pub(crate) requests: Mutex<Vec<Value>>,
    }

    impl ScriptedTransport {
        pub(crate) fn new(streams: Vec<String>) -> Self {
            Self { streams: Mutex::new(streams.into()), requests: Mutex::new(Vec::new()) }
        }
    }

    impl Transport for ScriptedTransport {
        fn probe_models(
            &self,
            _base_url: &str,
            _api_key: Option<&str>,
            _headers: &[(String, String)],
        ) -> Result<Vec<Metadata>, String> {
            Ok(vec![Metadata { id: "Qwen/Qwen3-Coder".into(), ..Default::default() }])
        }

        fn stream_chat(
            &self,
            _model: &ResolvedModel,
            body: &ChatBody<'_>,
            step: usize,
            _cancel: &Cancel,
            on_delta: &mut dyn FnMut(StreamDelta),
        ) -> anyhow::Result<StepResponse> {
            self.requests.lock().unwrap().push(body.to_value());
            let sse = self.streams.lock().unwrap().pop_front().expect("unexpected extra completion call");
            // A server that refuses: what it says instead of answering.
            if let Some(refusal) = sse.strip_prefix("REFUSED ") {
                anyhow::bail!("{refusal}");
            }
            let mut parser = StreamParser::new(step, crate::llm::models::Protocol::ChatCompletions);
            for line in sse.lines() {
                let mut deltas = Vec::new();
                let done = parser.feed_line(line, &mut deltas)?;
                for delta in deltas {
                    on_delta(delta);
                }
                if done {
                    break;
                }
            }
            let mut tail = Vec::new();
            let finished = parser.finish(&mut tail);
            for delta in tail {
                on_delta(delta);
            }
            Ok(finished)
        }
    }

    #[test]
    fn a_provider_that_was_away_gives_its_limits_once_it_is_back() {
        use crate::llm::discovery::{FRESH, RETRY};
        use std::sync::atomic::{AtomicUsize, Ordering};
        /// Answers nothing the first time it is asked for its models.
        struct Away(AtomicUsize);
        impl Transport for Away {
            fn probe_models(&self, _: &str, _: Option<&str>, _: &[(String, String)]) -> Result<Vec<Metadata>, String> {
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    return Err("connection refused".into());
                }
                Ok(vec![Metadata { id: "m".into(), window: Some(131_072), vision: Some(true), ..Default::default() }])
            }
            fn stream_chat(
                &self,
                _: &ResolvedModel,
                _: &crate::llm::client::ChatBody<'_>,
                _: usize,
                _: &crate::Cancel,
                _: &mut dyn FnMut(crate::llm::client::StreamDelta),
            ) -> anyhow::Result<crate::llm::client::StepResponse> {
                unreachable!()
            }
        }
        let dir = crate::test_temp::path("provider-away");
        std::fs::create_dir_all(&dir).unwrap();
        let config = "[providers.v]\nbase_url = 'http://127.0.0.1:8000/v1'\n[[providers.v.models]]\nid = 'm'\n";
        std::fs::write(dir.join("models.toml"), config).unwrap();
        let server = Arc::new(Away(AtomicUsize::new(0)));
        let engine = Engine::in_folder(&dir).with_transport(server.clone());
        let window = || engine.resolve_model(None).unwrap().context_window;
        // One turn asks more than once: a provider that is away is waited for once.
        assert_eq!((window(), window()), (models::DEFAULT_CONTEXT_WINDOW, models::DEFAULT_CONTEXT_WINDOW));
        assert_eq!(server.0.load(Ordering::SeqCst), 1);
        engine.catalog.age("v", RETRY);
        assert_eq!(window(), 131_072);
        // What it said stays known to who does not ask it, also once it is old.
        engine.catalog.age("v", FRESH);
        assert_eq!(engine.context_window(None), Some(131_072));
        assert!(engine.choices()[0].vision);
        assert_eq!(server.0.load(Ordering::SeqCst), 2);
    }

    pub(crate) fn scripted(streams: Vec<String>) -> (Engine, Arc<ScriptedTransport>, Request) {
        let dir = crate::test_temp::path("agent-scripted");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("models.toml"),
            "[providers.local]\nbase_url='http://localhost/v1'\n[[providers.local.models]]\nid='unserved'\n",
        )
        .unwrap();
        let server = Arc::new(ScriptedTransport::new(streams));
        let engine = Engine::in_folder(&dir).with_transport(server.clone());
        (engine, server, Request { prompt: "go".into(), workspace: Some(dir), ..Request::default() })
    }

    fn run(engine: &Engine, request: Request, allow: bool) -> Vec<Event> {
        let (tx, rx) = mpsc::channel();
        let handle = engine.start(request, Box::new(move |event| drop(tx.send(event))));
        let mut events = Vec::new();
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(5)) {
            if let Event::NeedsApproval(ask) = &event {
                handle.answer(&ask.id, allow);
            }
            events.push(event);
        }
        events
    }

    pub(crate) fn answer(delta: Value, reason: &str) -> String {
        format!("data: {}\n\ndata: [DONE]\n", json!({"choices":[{"delta":delta,"finish_reason":reason}]}))
    }

    pub(crate) fn tool(name: &str, args: Value) -> String {
        answer(
            json!({"tool_calls":[{"index":0,"id":"call","function":{"name":name,"arguments":args.to_string()}}]}),
            "tool_calls",
        )
    }

    fn read_batch(ranges: &[(usize, usize)]) -> String {
        let calls: Vec<_> = ranges.iter().enumerate().map(|(index, (offset, limit))| {
            let args = json!({"path":"paper.txt", "offset":offset, "limit":limit});
            json!({"index":index,"id":format!("read-{index}"),"function":{"name":"read","arguments":args.to_string()}})
        }).collect();
        answer(json!({"tool_calls":calls}), "tool_calls")
    }

    #[test]
    fn usage_is_reported_once_for_each_completed_request_of_a_turn_its_child_and_a_summary() {
        use crate::UsageKind::{Compaction, Conversation, Subagent};
        let reply = answer(json!({"content":"done"}), "stop").replace(
            "data: [DONE]",
            "data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":3}}\n\ndata: [DONE]",
        );
        let (engine, _, mut request) = scripted(vec![
            "REFUSED maximum context length".into(),
            tool("subagent", json!({"task":"inspect"})),
            reply.clone(),
            reply.clone(),
            reply,
        ]);
        let path = engine.models_store().path();
        let mut config = std::fs::read_to_string(path).unwrap();
        config.push_str("max_tokens = 4096\nprice = { input = 10, output = 20 }\n");
        std::fs::write(path, config).unwrap();
        request.project_rules = true;
        let mut events = run(&engine, request, true);
        let Event::Started { session, .. } = events[0].clone() else { panic!("{events:?}") };
        engine.compact_with(&session, None, &crate::Cancel::new(), &mut |event| events.push(event)).unwrap();
        let used: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Usage(used) => Some(used),
                _ => None,
            })
            .collect();
        // The request that the server refused reported nothing to count.
        assert_eq!(used.iter().map(|u| u.kind).collect::<Vec<_>>(), [Conversation, Subagent, Conversation, Compaction]);
        assert_eq!(used[0].tokens.total, None);
        assert_eq!(used[1].tokens.cost(used[1].price.unwrap()), Some(160));
    }

    #[test]
    fn reasoning_effort_overrides_only_the_requested_turn() {
        let (engine, server, request) = scripted(vec![answer(json!({"content":"ok"}), "stop"); 3]);
        run(&engine, request.clone(), false);
        let path = engine.models_store().path();
        let mut text = std::fs::read_to_string(path).unwrap();
        text.push_str("extra_body = { reasoning_effort = 'low', top_k = 12 }\n");
        std::fs::write(path, text).unwrap();
        run(&engine, Request { effort: Some(" custom ".into()), ..request.clone() }, false);
        run(&engine, request, false);
        let bodies = server.requests.lock().unwrap();
        assert!(bodies[0].get("reasoning_effort").is_none());
        assert_eq!(bodies[1]["reasoning_effort"], "custom");
        assert_eq!(bodies[1]["top_k"], 12);
        assert_eq!(bodies[2]["reasoning_effort"], "low");
    }

    #[test]
    fn check_requires_the_requested_model_to_be_served() {
        let (engine, _, _) = scripted(vec![]);
        assert!(engine.check().unwrap_err().contains("local/unserved"));
        let path = engine.models_store().path();
        let mut text = std::fs::read_to_string(path).unwrap();
        text.push_str("[[providers.local.models]]\nid='Qwen/Qwen3-Coder'\n");
        std::fs::write(path, text).unwrap();
        assert!(engine.check_model(Some("Qwen/Qwen3-Coder")).is_ok());
        assert!(engine.check_model(Some("unknown")).is_err());
    }

    #[test]
    fn project_guides_refresh_on_resume_and_precede_direct_nested_writes() {
        let write = tool("write", json!({"path":"src/sub/x","content":"x"}));
        let done = answer(json!({"content":"done"}), "stop");
        let (engine, server, mut req) = scripted(vec![write.clone(), write.clone(), done.clone(), write, done]);
        let root = req.workspace.clone().unwrap();
        std::fs::create_dir_all(root.join("src/sub")).unwrap();
        for (file, body) in [
            ("AGENTS.md", "Read CLAUDE.md"),
            ("CLAUDE.md", "root conventions"),
            ("REVIEW.md", "root review"),
            ("src/AGENTS.md", "nested policy"),
            ("src/sub/CLAUDE.md", "nested conventions"),
            ("src/sub/REVIEW.md", "nested review"),
        ] {
            std::fs::write(root.join(file), body).unwrap();
        }
        req.project_rules = true;
        let first = run(&engine, req.clone(), true);
        assert_eq!(first.iter().filter(|ev| matches!(ev, Event::NeedsApproval(_))).count(), 1);
        assert_eq!(std::fs::read_to_string(root.join("src/sub/x")).unwrap(), "x");
        let Event::Started { session, .. } = &first[0] else { panic!() };
        req.resume = Some(session.clone());
        req.persona = "updated persona".into();
        std::fs::write(root.join("REVIEW.md"), "revised review").unwrap();
        let second = run(&engine, req, true);
        assert_eq!(second.iter().filter(|ev| matches!(ev, Event::NeedsApproval(_))).count(), 1);
        let requests = server.requests.lock().unwrap();
        let system = |ix: usize| requests[ix]["messages"][0]["content"].as_str().unwrap();
        for value in ["Read CLAUDE.md", "root conventions", "root review"] {
            assert!(system(0).contains(value));
        }
        // The server's cached prefix survives: nested guidance follows the conversation.
        assert_eq!(system(0), system(2));
        let notice = requests[1]["messages"][4]["content"].as_str().unwrap();
        assert!(notice.starts_with(threads::NOTICE));
        for value in ["nested policy", "nested conventions", "nested review"] {
            assert!(!system(0).contains(value));
            assert_eq!(notice.matches(value).count(), 1);
            assert_eq!(requests[4]["messages"].to_string().matches(value).count(), 1);
        }
        assert!(requests[1]["messages"][3]["content"].as_str().unwrap().contains("Not applied"));
        assert!(system(3).contains("revised review") && system(3).contains("updated persona"));
        assert!(!system(3).contains("root review"));
    }

    #[test]
    fn steering_skips_an_unstarted_write_and_preserves_tool_pairs_in_one_turn() {
        let (engine, server, request) = scripted(vec![
            tool("write", json!({"path":"skip.txt","content":"old"})),
            answer(json!({"content":"updated"}), "stop"),
        ]);
        let folder = request.workspace.clone().unwrap();
        let (give, taken) = mpsc::channel::<TurnHandle>();
        let (tx, rx) = mpsc::channel();
        let sink = move |event| {
            // On the thread of the turn, so that both are there before it waits. The first would end the wait.
            if matches!(event, Event::NeedsApproval(_)) {
                let handle = taken.recv().unwrap();
                assert!(handle.steer("one", "Avoid writes"));
                assert!(handle.steer("two", "Explain instead"));
            }
            drop(tx.send(event));
        };
        let handle = engine.start(request, Box::new(sink));
        give.send(handle.clone()).unwrap();
        let events = rx.into_iter().collect::<Vec<_>>();
        let Event::Started { session, .. } = &events[0] else { panic!("{events:?}") };
        assert!(matches!(events.last(), Some(Event::Done { .. })), "{events:?}");
        let receipts: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Steered(id) => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(receipts, ["one", "two"]);
        assert!(!folder.join("skip.txt").exists());
        assert!(!handle.steer("late", "again"));
        let requests = server.requests.lock().unwrap();
        let messages = &requests[1]["messages"];
        assert_eq!(messages[0], requests[0]["messages"][0]);
        assert_eq!(messages[3]["tool_call_id"], messages[2]["tool_calls"][0]["id"]);
        assert_eq!(messages[4]["role"], "user");
        let note = messages[4]["content"].as_str().unwrap();
        assert!(note.find("Avoid writes").unwrap() < note.find("Explain instead").unwrap());
        assert_eq!(engine.threads().turns(session).unwrap().len(), 1);
    }

    #[test]
    fn a_summary_keeps_what_the_user_added_and_says_which_call_was_skipped() {
        let (engine, server, request) = scripted(vec![
            tool("write", json!({"path":"skip.txt","content":"old"})),
            answer(json!({"content":"updated"}), "stop"),
            answer(json!({"content":"notes"}), "stop"),
        ]);
        let (tx, rx) = mpsc::channel();
        let handle = engine.start(request, Box::new(move |event| drop(tx.send(event))));
        let recv = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let Event::Started { session, .. } = recv() else { panic!() };
        assert!(matches!(recv(), Event::Usage(_)));
        assert!(matches!(recv(), Event::NeedsApproval(_)));
        assert!(handle.steer("one", "Keep the public API"));
        assert!(matches!(rx.into_iter().last(), Some(Event::Done { .. })));
        engine.compact(&session, None, &Cancel::new()).unwrap();
        let requests = server.requests.lock().unwrap();
        // The model is sent the notice, and not what the transcript keeps beside it.
        assert!(!requests[1].to_string().contains(threads::INPUT));
        let source = requests[2]["messages"][1]["content"].as_str().unwrap();
        assert!(source.contains("\nuser: Keep the public API"), "{source}");
        assert!(source.contains("(not executed)"), "{source}");
        assert!(!source.contains(threads::NOTICE), "{source}");
    }

    #[test]
    fn steering_replaces_a_whole_batch_without_blacklisting_a_later_proposal() {
        let action = json!({"name":"write","arguments":json!({"path":"a","content":"old"}).to_string()});
        let calls: Vec<_> = (0..4).map(|i| json!({"index":i,"id":format!("w{i}"),"function":action})).collect();
        let (engine, server, request) = scripted(vec![
            answer(json!({"tool_calls":calls}), "tool_calls"),
            tool("write", json!({"path":"a","content":"old"})),
            answer(json!({"content":"updated"}), "stop"),
        ]);
        let path = request.workspace.as_ref().unwrap().join("a");
        let (tx, rx) = mpsc::channel();
        let handle = engine.start(request, Box::new(move |event| tx.send(event).unwrap()));
        let mut approvals = 0;
        while let Ok(event) = rx.recv_timeout(Duration::from_secs(5)) {
            if let Event::NeedsApproval(ask) = event {
                approvals += 1;
                assert!(!path.exists());
                // The call that waits gives way to the instruction without an answer.
                if approvals == 1 {
                    assert!(handle.steer("change", "Ask me again for just one write"));
                } else {
                    handle.answer(&ask.id, true);
                }
            }
        }
        assert_eq!(approvals, 2);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "old");
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests[1]["messages"].to_string().matches(threads::SUPERSEDED).count(), 4);
    }

    #[test]
    fn steering_during_the_final_stream_runs_another_step_before_done() {
        let (engine, server, request) =
            scripted(vec![answer(json!({"content":"original"}), "stop"), answer(json!({"content":"revised"}), "stop")]);
        let (tx, rx) = mpsc::channel();
        let (proceed, wait) = mpsc::channel();
        let handle = engine.start(
            request,
            Box::new(move |event| {
                let pause = matches!(&event, Event::Text(text) if text == "original");
                tx.send(event).unwrap();
                if pause {
                    wait.recv_timeout(Duration::from_secs(5)).unwrap();
                }
            }),
        );
        let recv = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let Event::Started { session, .. } = recv() else { panic!() };
        assert!(matches!(recv(), Event::Text(_)));
        assert!(handle.steer("a", "Please revise"));
        proceed.send(()).unwrap();
        let remaining = rx.into_iter().collect::<Vec<_>>();
        assert!(remaining.contains(&Event::Steered("a".into())));
        assert!(matches!(remaining.last(), Some(Event::Done { .. })));
        assert_eq!(server.requests.lock().unwrap().len(), 2);
        let turns = engine.threads().turns(&session).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!((&*turns[0].prompt, &*turns[0].reply), ("go", "revised"));
    }

    #[test]
    fn a_turn_owns_its_prompt_until_done_and_allows_an_immediate_resume() {
        let (engine, server, mut req) = scripted(vec![
            tool("list", json!({})),
            answer(json!({"content":"listed"}), "stop"),
            answer(json!({"content":"resumed"}), "stop"),
        ]);
        let (tx, rx) = mpsc::channel();
        let handle = engine.start(req.clone(), Box::new(move |event| drop(tx.send(event))));
        let recv = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let Event::Started { session, .. } = recv() else { panic!() };
        assert!(matches!(recv(), Event::Usage(_)));
        let Event::NeedsApproval(ask) = recv() else { panic!() };
        req.resume = Some(session.clone());
        req.prompt = "other".into();
        let busy = run(&engine, req.clone(), true);
        assert!(matches!(&busy[..], [Event::Failed(why)] if why.contains("busy")), "{busy:?}");
        assert_eq!(server.requests.lock().unwrap().len(), 1);
        handle.answer(&ask.id, true);
        while !matches!(recv(), Event::Done { .. }) {}
        assert!(matches!(run(&engine, req, true).last(), Some(Event::Done { .. })));
        let turns = engine.threads().turns(&session).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!((&*turns[0].prompt, &*turns[0].reply), ("go", "listed"));
        assert_eq!((&*turns[1].prompt, &*turns[1].reply), ("other", "resumed"));
    }

    #[test]
    fn a_changed_nested_guide_blocks_an_immediate_write_on_resume() {
        let write = tool("write", json!({"path":"src/new.txt","content":"blocked"}));
        let done = answer(json!({"content":"ok"}), "stop");
        let (engine, server, mut req) = scripted(vec![tool("list", json!({"path":"src"})), done.clone(), write, done]);
        let dir = req.workspace.as_ref().unwrap().join("src");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("CLAUDE.md"), "Use old names.").unwrap();
        req.project_rules = true;
        let first = run(&engine, req.clone(), true);
        let Event::Started { session, .. } = &first[0] else { panic!() };
        std::fs::write(dir.join("CLAUDE.md"), "Use new names.").unwrap();
        req.resume = Some(session.clone());
        let second = run(&engine, req, true);
        assert!(!second.iter().any(|ev| matches!(ev, Event::NeedsApproval(_))));
        assert!(!dir.join("new.txt").exists());
        let requests = server.requests.lock().unwrap();
        let last = requests[3]["messages"].as_array().unwrap().last().unwrap();
        assert!(last["content"].as_str().unwrap().contains("Use new names."));
    }

    #[test]
    fn a_fork_sends_only_the_selected_history_and_uses_its_own_scratch_folder() {
        let answers =
            ["first reply", "later reply", "another direction"].map(|text| answer(json!({"content":text}), "stop"));
        let (engine, server, mut req) = scripted(answers.into());
        let events = run(&engine, req.clone(), false);
        let Event::Started { session, .. } = &events[0] else { panic!() };
        req.resume = Some(session.clone());
        req.prompt = "parent only".into();
        run(&engine, req.clone(), false);
        let child = engine.threads().fork(session, 1).unwrap();
        req.resume = Some(child.clone());
        req.prompt = "child only".into();
        let events = run(&engine, req, false);
        assert!(matches!(events.last(), Some(Event::Done { .. })));
        let requests = server.requests.lock().unwrap();
        let sent = requests[2]["messages"].as_array().unwrap();
        assert_eq!(sent.len(), 4);
        assert!(sent[0]["content"].as_str().unwrap().contains(&child));
        assert_eq!(sent[2]["content"], "first reply");
        assert_eq!(sent[3]["content"], "child only");
        assert_eq!(engine.threads().turns(session).unwrap()[1].prompt, "parent only");
        assert_eq!(engine.threads().turns(&child).unwrap()[1].reply, "another direction");
    }

    #[test]
    fn a_child_gets_only_its_own_task_and_read_tools_then_returns_one_report() {
        let (engine, server, mut req) = scripted(vec![
            tool("subagent", json!({"task":"Inspect input"})),
            tool("write", json!({"path":"blocked","content":"no"})),
            tool("read", json!({"path":"input"})),
            answer(json!({"content":"Child report"}), "stop"),
            answer(json!({"content":"Parent answer"}), "stop"),
        ]);
        req.project_rules = true;
        req.prompt = "Private parent context".into();
        let dir = req.workspace.clone().unwrap();
        std::fs::write(dir.join("input"), "child read result").unwrap();
        let events = run(&engine, req, true);
        assert!(!dir.join("blocked").exists());
        assert_eq!(engine.threads().tree().unwrap().len(), 1);
        assert_eq!(events.iter().filter(|e| matches!(e, Event::Started { .. })).count(), 1);
        assert_eq!(events.iter().filter(|e| matches!(e, Event::Done { .. })).count(), 1);
        assert!(!events.iter().any(|e| matches!(e, Event::Text(t) if t.contains("Child report"))));
        let requests = server.requests.lock().unwrap();
        assert!(requests[0]["tools"].to_string().contains("subagent"));
        let child = &requests[1];
        assert_eq!(child["messages"][1]["content"], "Inspect input");
        assert!(!child.to_string().contains("Private parent context"));
        let names: Vec<_> =
            child["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["read", "list", "search", "repo_map"]);
        assert!(requests[3]["messages"].to_string().contains("child read result"));
        assert!(requests[4]["messages"].to_string().contains("Child report"));
        assert!(!requests[4]["messages"].to_string().contains("child read result"));
    }

    #[test]
    fn automatic_routing_keeps_one_model_per_turn_and_honors_explicit_overrides() {
        let done = || answer(json!({"content":"done"}), "stop");
        let (engine, server, mut request) = scripted(vec![
            tool("subagent", json!({"task":"inspect"})),
            done(),
            done(),
            done(),
            done(),
            tool("subagent", json!({"task":"inspect"})),
            done(),
            done(),
        ]);
        request.project_rules = true;
        let config = r#"
default_model="v/full"
[routing]
fast="v/quick"
fast_max_chars=3
[providers.v]
base_url="http://localhost/v1"
[[providers.v.models]]
id="full"
[[providers.v.models]]
id="quick"
"#;
        assert!(crate::llm::models::ModelsBook::read(&config.replace("v/quick", "v/missing")).is_err());
        std::fs::write(engine.models_store().path(), config).unwrap();
        request.prompt = "longer task".into();
        let events = run(&engine, request.clone(), true);
        assert!(
            events.iter().any(
                |event| matches!(event,Event::Usage(u) if u.kind==crate::UsageKind::Subagent && u.model=="v/quick")
            )
        );
        request.prompt = "短".into();
        run(&engine, request.clone(), true);
        request.effort = Some("high".into());
        run(&engine, request.clone(), true);
        request.model = Some("v/full".into());
        run(&engine, request, true);
        let requests = server.requests.lock().unwrap();
        let models = requests.iter().map(|r| r["model"].as_str().unwrap()).collect::<Vec<_>>();
        assert_eq!(models, ["full", "quick", "full", "quick", "full", "full", "full", "full"]);
    }

    #[test]
    fn a_model_cannot_grant_its_own_child_edit_access() {
        let (engine, server, mut request) = scripted(vec![
            tool("subagent", json!({"task":"modify", "mode":"edit"})),
            answer(json!({"content":"Read only."}), "stop"),
        ]);
        request.project_rules = true;
        run(&engine, request, true);
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1]["messages"].to_string().contains("Subagent edits are disabled"));
    }

    #[test]
    fn editing_child_cannot_leave_the_project_and_its_changes_belong_to_the_parent() {
        let (engine, server, mut req) = scripted(vec![
            tool("subagent", json!({"task":"Edit file","mode":"edit"})),
            tool("write", json!({"path":"../outside","content":"not permitted"})),
            tool("write", json!({"path":"file","content":"changed"})),
            answer(json!({"content":"Updated file"}), "stop"),
            answer(json!({"content":"Done."}), "stop"),
        ]);
        let engine = engine.with_subagent_edits(true);
        let root = req.workspace.clone().unwrap();
        let project = root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        req.workspace = Some(project.clone());
        req.project_rules = true;
        let events = run(&engine, req, true);
        let Event::Started { session, .. } = &events[0] else { panic!() };
        let approvals: Vec<_> =
            events.iter().filter_map(|e| if let Event::NeedsApproval(ask) = e { Some(ask) } else { None }).collect();
        assert_eq!(approvals.len(), 2);
        assert_ne!(approvals[0].id, approvals[1].id);
        assert_eq!(approvals[0].tool, "subagent");
        assert_eq!(approvals[1].tool, "write");
        assert!(server.requests.lock().unwrap()[2]["messages"].to_string().contains("limited to the project"));
        assert!(!root.join("outside").exists());
        assert_eq!(std::fs::read_to_string(project.join("file")).unwrap(), "changed");
        engine.threads().rollback(session, &project).unwrap();
        assert!(!project.join("file").exists());
    }

    #[test]
    fn stopping_the_parent_releases_a_pending_child_approval() {
        let (engine, _, mut req) = scripted(vec![
            tool("subagent", json!({"task":"Edit","mode":"edit"})),
            tool("write", json!({"path":"file","content":"blocked"})),
        ]);
        req.project_rules = true;
        let dir = req.workspace.clone().unwrap();
        let (tx, rx) = mpsc::channel();
        let engine = engine.with_subagent_edits(true);
        let handle = engine.start(req, Box::new(move |e| drop(tx.send(e))));
        let mut pending = false;
        loop {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Event::NeedsApproval(ask)) if ask.tool == "subagent" => handle.answer(&ask.id, true),
                Ok(Event::NeedsApproval(ask)) => {
                    assert_eq!(ask.tool, "write");
                    pending = true;
                    handle.stop();
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(error) => panic!("{error}"),
            }
        }
        assert!(pending && !dir.join("file").exists());
        assert_eq!(engine.threads().tree().unwrap().len(), 1);
    }

    #[test]
    fn hooks_wrap_only_approved_calls_and_cannot_hide_a_completed_write() {
        use crate::turn::hooks::{HookCall, ToolHook};
        struct Policy(Arc<Mutex<Vec<String>>>);
        impl ToolHook for Policy {
            fn before(&self, call: &HookCall<'_>) -> anyhow::Result<Option<String>> {
                self.0.lock().unwrap().push(format!("before {}", call.tool));
                anyhow::ensure!(call.args["path"] != "protected", "protected");
                Ok(None)
            }
            fn after(&self, call: &HookCall<'_>, result: &crate::tools::ToolOutcome) -> anyhow::Result<Option<String>> {
                self.0.lock().unwrap().push(format!("after {} {}", call.tool, result.failed));
                anyhow::ensure!(call.tool != "write", "audit unavailable");
                Ok(None)
            }
        }
        let write = |path| tool("write", json!({"path":path,"content":"x"}));
        let done = answer(json!({"content":"done"}), "stop");
        let (engine, server, req) = scripted(vec![
            write("protected"),
            tool("read", json!({"path":"missing"})),
            write("allowed"),
            done.clone(),
            write("denied"),
            done,
        ]);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let engine = engine.with_hook(Policy(seen.clone()));
        let dir = req.workspace.clone().unwrap();
        let events = run(&engine, req.clone(), true);
        run(&engine, req, false);
        assert_eq!(
            *seen.lock().unwrap(),
            ["before write", "before read", "after read true", "before write", "after write false"]
        );
        assert!(events.iter().any(
            |e| matches!(e, Event::ToolResult {failed:false,warning:Some(why),..} if why.contains("audit unavailable"))
        ));
        assert!(server.requests.lock().unwrap()[1]["messages"].to_string().contains("Blocked by before hook"));
        assert!(!dir.join("protected").exists() && !dir.join("denied").exists());
        assert_eq!(std::fs::read_to_string(dir.join("allowed")).unwrap(), "x");
    }

    #[test]
    fn an_after_hook_warning_does_not_invalidate_the_saved_plan() {
        struct Audit;
        impl crate::turn::hooks::ToolHook for Audit {
            fn after(
                &self,
                _: &crate::turn::hooks::HookCall<'_>,
                _: &crate::tools::ToolOutcome,
            ) -> anyhow::Result<Option<String>> {
                anyhow::bail!("log unavailable")
            }
        }
        let (engine, server, req) = scripted(vec![
            tool("update_plan", json!({"steps":[{"step":"Review","status":"pending"}]})),
            answer(json!({"content":"Progress saved."}), "stop"),
        ]);
        let engine = engine.with_hook(Audit);
        let events = run(&engine, req, true);
        let Event::Started { session, .. } = &events[0] else { panic!() };
        assert!(engine.threads().plan(session).unwrap().is_some());
        assert!(
            events.iter().any(
                |event| matches!(event, Event::ToolResult{warning:Some(why),..} if why.contains("log unavailable"))
            )
        );
        assert!(!server.requests.lock().unwrap()[1].to_string().contains("log unavailable"));
    }

    #[test]
    fn compacted_context_preserves_goals_plans_and_original_fork_points() {
        let (engine, server, mut req) = scripted(vec![
            answer(json!({"content":"Decided to use SQLite."}), "stop")
                .replace("data: [DONE]", "data: {\"choices\":[],\"usage\":{\"total_tokens\":590}}\n\ndata: [DONE]"),
            answer(json!({"content":"Next."}), "stop"),
            answer(json!({"content":"Resumed."}), "stop"),
        ]);
        let store = engine.threads();
        let original = vec![
            json!({"role":"system","content":"initial"}),
            json!({"role":"user","content":"Stay offline."}),
            json!({"role":"assistant","tool_calls":[{"id":"x","function":{"name":"read","arguments":"{\"path\":\"db.rs\"}"}}]}),
            json!({"role":"tool","tool_call_id":"x","content":"1: PRIVATE FILE BODY"}),
            json!({"role":"assistant","tool_calls":[{"id":"p","function":{"name":"update_plan","arguments":"{\"steps\":[{\"step\":\"Check migrations\",\"status\":\"pending\"}]}"}}]}),
            json!({"role":"tool","tool_call_id":"p","content":"Plan 0/1\n[ ] Check migrations"}),
            json!({"role":"assistant","content":"old ".repeat(35000)}),
            json!({"role":"user","content":"Use the chosen db."}),
            json!({"role":"assistant","content":"Recent reply."}),
        ];
        store.replace("long", &original).unwrap();
        req.resume = Some("long".into());
        req.prompt = "Continue.".into();
        req.turn_context = "one-time update".into();
        req.prompt_context = "only for this prompt".into();
        let events = run(&engine, req.clone(), true);
        assert!(!events.iter().any(|event| matches!(event, Event::PlanUpdated(_))));
        assert!(!events.iter().any(|event| matches!(event, Event::Text(t) if t.contains("SQLite"))));
        assert!(events.iter().any(|event| matches!(event, Event::Usage(used) if used.tokens.total == Some(590))));
        assert!(!events.iter().any(|event| matches!(event, Event::Context { .. })));
        req.turn_context.clear();
        req.prompt_context.clear();
        run(&engine, req, true);
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].get("tools").is_none());
        let source = requests[0]["messages"].to_string();
        assert!(!source.contains("one-time update"));
        assert!(requests[1]["messages"][0]["content"].as_str().unwrap().ends_with("one-time update"));
        assert!(!requests[2].to_string().contains("one-time update"));
        assert!(!requests[2].to_string().contains("only for this prompt"));
        let saved = json!(store.load("long").unwrap()).to_string();
        assert!(!saved.contains("one-time update") && !saved.contains("only for this prompt"));
        assert!(source.contains("db.rs") && !source.contains("PRIVATE FILE BODY"));
        let view = &requests[1]["messages"];
        assert_eq!(view[1], original[1]);
        assert_eq!(view[2]["role"], "assistant");
        assert!(view[2]["content"].as_str().unwrap().contains("SQLite"));
        assert!(view[2]["content"].as_str().unwrap().contains("Check migrations"));
        assert_eq!(view[3], original[7]);
        assert_eq!(view[4], original[8]);
        assert_eq!(view[5]["content"], "only for this prompt\n\nContinue.");
        assert_eq!(requests[2]["messages"][2], view[2]);
        assert_eq!(store.turns("long").unwrap().len(), 4);
        let branch = store.fork("long", 1).unwrap();
        assert_eq!(store.load(&branch).unwrap()[1..], original[1..7]);
        assert!(store.plan(&branch).unwrap().is_some());
    }

    #[test]
    fn summary_failure_falls_back_to_local_evidence_without_executing_calls() {
        let (engine, _, req) = scripted(vec![tool("write", json!({"path":"bad","content":"bad"}))]);
        let store = engine.threads();
        let history = vec![
            json!({"role":"system"}),
            json!({"role":"user","content":"do this"}),
            json!({"role":"assistant","content":"note ".repeat(2000)}),
        ];
        store.replace("old", &history).unwrap();
        let summary = engine.compact("old", None, &crate::Cancel::new()).unwrap().unwrap();
        assert!(!summary.by_model && summary.notes.contains("Local excerpts"));
        assert!(!req.workspace.unwrap().join("bad").exists());
        assert_eq!(store.load("old").unwrap(), history);
        assert!(engine.compact("old", None, &crate::Cancel::new()).unwrap().is_none());
    }

    #[test]
    fn plan_progress_survives_resume_fork_and_an_invalid_update() {
        use crate::turn::plan::Status;
        let update = |status| {
            tool(
                "update_plan",
                json!({"steps":[
                    {"step":"Inspect", "status":"completed"},
                    {"step":"Test", "status":status}
                ]}),
            )
        };
        let done = answer(json!({"content":"progress"}), "stop");
        let (engine, _, mut req) = scripted(vec![
            update("in_progress"),
            done.clone(),
            tool("update_plan", json!({"steps":[]})),
            done.clone(),
            update("completed"),
            done,
        ]);
        // The host is not asked about a record of progress: it is kept with every other call refused.
        let first = run(&engine, req.clone(), false);
        assert!(!first.iter().any(|event| matches!(event, Event::NeedsApproval(_))));
        let Event::Started { session, .. } = &first[0] else { panic!() };
        let store = engine.threads();
        let plan = store.plan(session).unwrap().unwrap();
        assert_eq!(first[first.len() - 2], Event::PlanUpdated(plan.clone()));
        assert_eq!(plan.next_step().unwrap().status, Status::InProgress);
        req.resume = Some(session.clone());
        req.prompt = plan.resume_prompt().unwrap();
        let invalid = run(&engine, req.clone(), true);
        assert!(!invalid.iter().any(|event| matches!(event, Event::PlanUpdated(_))));
        assert_eq!(store.plan(session).unwrap().unwrap(), plan);
        run(&engine, req, true);
        assert!(store.plan(session).unwrap().unwrap().resume_prompt().is_err());
        let branch = store.fork(session, 1).unwrap();
        assert_eq!(store.plan(&branch).unwrap().unwrap(), plan);
    }

    #[test]
    fn only_successful_approved_native_writes_create_undo_points() {
        let write = tool("write", json!({"path":"note.txt","content":"one\r\ntwo"}));
        let done = answer(json!({"content":"done"}), "stop");
        let (engine, _, req) = scripted(vec![
            write.clone(),
            tool("edit", json!({"path":"note.txt","old_text":"one","new_text":"first"})),
            tool("patch", json!({"path":"note.txt","edits":[{"old_text":"two","new_text":"second"}]})),
            tool("edit", json!({"path":"note.txt","old_text":"missing","new_text":"x"})),
            done.clone(),
            write,
            done,
        ]);
        let dir = req.workspace.clone().unwrap();
        let events = run(&engine, req.clone(), true);
        let Event::Started { session, .. } = &events[0] else { panic!() };
        let store = Engine::in_folder(&dir);
        let store = store.threads();
        let path = dir.join("note.txt");
        assert_eq!(store.checkpoints(session).unwrap().len(), 3);
        assert!(store.rollback(session, &dir.join("other")).is_err());
        std::fs::write(&path, "manual").unwrap();
        assert!(store.rollback(session, &dir).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "manual");
        std::fs::write(&path, "first\r\nsecond").unwrap();
        store.rollback(session, &dir).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "first\r\ntwo");
        store.rollback(session, &dir).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\r\ntwo");
        store.rollback(session, &dir).unwrap();
        assert!(!path.exists());
        let denied = run(&engine, req, false);
        let Event::Started { session, .. } = &denied[0] else { panic!() };
        assert!(store.checkpoints(session).unwrap().is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn only_local_shells_get_a_stable_per_thread_temp_directory() {
        let done = answer(json!({"content":"done"}), "stop");
        let (engine, server, req) = scripted(vec![done; 5]);
        let first = run(&engine, req.clone(), false);
        let Event::Started { session, .. } = &first[0] else { panic!() };
        let dir = std::env::temp_dir().join(".wnk").join(session);
        run(&engine, Request { resume: Some(session.clone()), ..req.clone() }, false);
        let second = run(&engine, req.clone(), false);
        let Event::Started { session: other, .. } = &second[0] else { panic!() };
        run(&engine, Request { workspace_label: Some("remote".into()), ..req.clone() }, false);
        run(&engine.with_tools(Vec::new()), req, false);

        let requests = server.requests.lock().unwrap();
        let system = |ix: usize| requests[ix]["messages"][0]["content"].as_str().unwrap();
        assert!(system(0).contains(dir.to_str().unwrap()));
        assert_eq!(system(0), system(1));
        assert_ne!(session, other);
        let other_dir = std::env::temp_dir().join(".wnk").join(other);
        assert!(system(2).contains(other_dir.to_str().unwrap()));
        assert!(!system(3).contains(".wnk") && !system(4).contains(".wnk"));
        assert!(!dir.exists(), "a text-only reply needs no temp files");
    }

    #[test]
    fn guides_and_the_map_require_a_local_project_and_stay_inside_it() {
        let done = answer(json!({"content":"done"}), "stop");
        let (engine, server, mut req) =
            scripted(vec![done.clone(), done.clone(), tool("read", json!({"path":"../REVIEW.md"})), done]);
        let root = req.workspace.clone().unwrap();
        let folder = root.join("project");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(root.join("REVIEW.md"), "outside review").unwrap();
        std::fs::write(folder.join("CLAUDE.md"), "local guidance").unwrap();
        req.workspace = Some(folder);
        run(&engine, req.clone(), false);
        req.project_rules = true;
        req.workspace_label = Some("remote".into());
        run(&engine, req.clone(), false);
        req.workspace_label = None;
        run(&engine, req, false);
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 4);
        assert!(!requests[..2].iter().any(|body| body.to_string().contains("local guidance")));
        assert!(!requests[..2].iter().any(|body| body.to_string().contains("repo_map")));
        assert!(requests[2]["tools"].to_string().contains("repo_map"));
        assert!(!requests.iter().any(|body| body.to_string().contains("outside review")));
    }

    #[test]
    fn a_missing_or_truncated_answer_gets_one_text_only_follow_up() {
        for bad in [answer(json!({"content":"half"}), "length"), answer(json!({"reasoning":"thinking"}), "stop")] {
            let (engine, server, req) = scripted(vec![bad.clone(), bad.clone()]);
            let events = run(&engine, req, false);
            assert!(matches!(events.last(), Some(Event::Failed(_))), "{events:?}");
            let requests = server.requests.lock().unwrap();
            assert_eq!(requests.len(), 2);
            assert!(requests[1].get("tools").is_none());

            let (engine, _, req) = scripted(vec![bad, answer(json!({"content":"done"}), "stop")]);
            assert!(matches!(run(&engine, req, false).last(), Some(Event::Done { .. })));
        }
    }

    #[test]
    fn repeated_cutoff_is_history_but_never_a_fork_point_or_provider_metadata() {
        let (engine, server, mut req) = scripted(vec![
            answer(json!({"content":"First "}), "length"),
            answer(json!({"content":"second"}), "length"),
            answer(json!({"content":"Ready."}), "stop"),
        ]);
        let failed = run(&engine, req.clone(), false);
        let Event::Started { session, .. } = &failed[0] else { panic!() };
        assert!(matches!(failed.last(), Some(Event::Failed(_))));
        let store = engine.threads();
        assert!(store.turns(session).unwrap().is_empty());
        assert!(store.fork(session, 1).is_err());
        req.resume = Some(session.clone());
        req.prompt = "Continue".into();
        assert!(matches!(run(&engine, req, false).last(), Some(Event::Done { .. })));
        let turns = store.turns(session).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].prompt, "Continue");
        assert_eq!(store.load(session).unwrap()[4]["content"], "second");
        assert!(server.requests.lock().unwrap().iter().all(|req| !req.to_string().contains(threads::TRUNCATED)));
    }

    #[test]
    fn a_continuation_that_repeats_the_prefix_only_displays_new_text() {
        let (engine, _, req) = scripted(vec![
            answer(json!({"content":"The answer is "}), "length"),
            answer(json!({"content":"The answer is 42."}), "stop"),
        ]);
        let events = run(&engine, req, false);
        let reply: String = events
            .iter()
            .filter_map(|event| match event {
                Event::Text(piece) => Some(piece.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reply, "The answer is 42.");
        let Event::Started { session, .. } = &events[0] else { panic!() };
        let turns = engine.threads().turns(session).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].reply, reply);
        assert!(matches!(events.last(), Some(Event::Done { .. })));
    }

    #[test]
    fn a_final_answer_after_nothing_was_said_is_said_once() {
        // Nothing to compare it with: it shows as it comes, and is not sent again when it is whole.
        let (engine, _, req) =
            scripted(vec![answer(json!({"reasoning":"thinking"}), "stop"), answer(json!({"content":"done"}), "stop")]);
        let events = run(&engine, req, false);
        let reply: Vec<&str> = events
            .iter()
            .filter_map(|event| match event {
                Event::Text(piece) => Some(piece.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reply.concat(), "done");
    }

    #[test]
    fn text_recovery_never_replays_a_tool() {
        let (engine, _, req) = scripted(vec![
            answer(json!({"content":"half"}), "length"),
            tool("write", json!({"path":"x","content":"bad"})),
        ]);
        let events = run(&engine, req, true);
        assert!(!events.iter().any(|e| matches!(e, Event::NeedsApproval(_))));
        assert!(matches!(events.last(), Some(Event::Failed(_))));
    }

    #[test]
    fn a_reasoning_only_cutoff_does_not_charge_the_retry_for_discarded_tokens() {
        let cutoff = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"still working\"},\"finish_reason\":\"length\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"total_tokens\":32768}}\n\n",
            "data: [DONE]\n\n"
        );
        let (engine, server, req) = scripted(vec![cutoff.into(), answer(json!({"content":"Partial."}), "stop")]);
        let path = engine.models_store().path();
        let config = std::fs::read_to_string(path).unwrap();
        std::fs::write(path, format!("{config}max_tokens=16384\n")).unwrap();
        assert!(matches!(run(&engine, req, true).last(), Some(Event::Done { .. })));
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests[1]["max_tokens"], 16384);
        assert!(requests[1].get("tools").is_none());
        assert!(!requests[1].to_string().contains("still working"));
    }

    #[test]
    fn overlapping_reads_warn_then_finish_without_replaying_tools() {
        let (engine, server, req) = scripted(vec![
            read_batch(&[(1, 5)]),
            read_batch(&[(2, 2), (3, 3)]),
            read_batch(&[(1, 4)]),
            read_batch(&[(3, 1)]),
            read_batch(&[(2, 3)]),
            answer(json!({"content":"I read the paper. The report is unfinished."}), "stop"),
        ]);
        std::fs::write(req.workspace.as_ref().unwrap().join("paper.txt"), "a\nb\nc\nd\ne\n").unwrap();
        let events = run(&engine, req, true);
        assert!(matches!(events.last(), Some(Event::Done { note }) if note.contains("Repeated results")));
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 6);
        assert!(
            requests[3]["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap()
                .contains("already seen")
        );
        assert!(requests[4]["tools"].is_array());
        assert!(requests[5].get("tools").is_none());
        assert!(requests[5].get("tool_choice").is_none());
    }

    #[test]
    fn new_lines_in_a_batch_reset_the_streak_and_allow_delivery() {
        let (engine, server, req) = scripted(vec![
            read_batch(&[(1, 2)]),
            read_batch(&[(1, 2)]),
            read_batch(&[(1, 1)]),
            read_batch(&[(1, 1), (2, 2)]),
            read_batch(&[(2, 1)]),
            read_batch(&[(1, 2)]),
            tool("write", json!({"path":"report.html","content":"report"})),
            answer(json!({"content":"Created the report."}), "stop"),
        ]);
        let dir = req.workspace.clone().unwrap();
        std::fs::write(dir.join("paper.txt"), "a\nb\nc\n").unwrap();
        assert!(matches!(run(&engine, req, true).last(), Some(Event::Done { .. })));
        assert_eq!(std::fs::read_to_string(dir.join("report.html")).unwrap(), "report");
        assert!(server.requests.lock().unwrap().iter().all(|body| body["tools"].is_array()));
    }

    #[test]
    fn routine_compaction_keeps_every_page_in_the_pending_batch() {
        let batch = read_batch(&[(2, 1), (3, 1), (4, 1), (5, 1), (6, 1), (7, 1)]);
        let (engine, server, req) = scripted(vec![
            read_batch(&[(1, 1)]),
            batch.replace("data: [DONE]", "data: {\"choices\":[],\"usage\":{\"total_tokens\":30000}}\n\ndata: [DONE]"),
            answer(json!({"content":"Read all seven pages."}), "stop"),
        ]);
        std::fs::write(req.workspace.as_ref().unwrap().join("paper.txt"), format!("{}\n", "a".repeat(600)).repeat(7))
            .unwrap();
        assert!(matches!(run(&engine, req, true).last(), Some(Event::Done { .. })));
        let requests = server.requests.lock().unwrap();
        let pages: Vec<_> = requests[2]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| m["content"].as_str().unwrap())
            .collect();
        assert_eq!(pages.len(), 7);
        assert!(pages[0].contains("lines 1-1"));
        for (i, page) in pages.iter().enumerate().skip(1) {
            assert!(page.starts_with(&format!("{}: a", i + 1)));
        }
    }

    #[test]
    fn oversized_read_batches_send_pages_and_keep_the_full_results_on_disk() {
        let batch = read_batch(&[(1, 200), (201, 200), (401, 200), (601, 200)]);
        let (engine, server, req) = scripted(vec![batch, answer(json!({"content":"ok"}), "stop")]);
        let path = engine.models_store().path();
        let config = std::fs::read_to_string(path).unwrap();
        std::fs::write(path, format!("{config}context_window=8192\nmax_tokens=2048\n")).unwrap();
        std::fs::write(req.workspace.as_ref().unwrap().join("paper.txt"), format!("{}\n", "文".repeat(60)).repeat(800))
            .unwrap();
        let events = run(&engine, req, true);
        let Event::Started { session, .. } = &events[0] else { panic!() };
        assert!(matches!(events.last(), Some(Event::Done { .. })), "{events:?}");
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        let view = requests[1]["messages"].as_array().unwrap();
        let history = engine.threads().load(session).unwrap();
        assert_eq!(view.len(), history.len() - 1);
        assert!(requests[1]["max_tokens"].as_u64().unwrap() > 256);
        for (i, row) in view.iter().enumerate().filter(|(_, row)| row["role"] == "tool") {
            assert_eq!(row["tool_call_id"], history[i]["tool_call_id"]);
            let page = row["content"].as_str().unwrap();
            let original = history[i]["content"].as_str().unwrap();
            let last = crate::tools::read_lines(page).last().unwrap().0;
            assert!(page.contains(&format!("Next offset={}", last + 1)));
            assert!(original.starts_with(page.split_once("\n[Page").unwrap().0));
            assert!(original.len() > 10_000);
        }
    }

    #[test]
    fn lines_beyond_the_first_page_remain_new_evidence() {
        let mut streams = vec![read_batch(&[(1, 35)])];
        streams.extend((29..=34).map(|offset| read_batch(&[(offset, 1)])));
        streams.push(answer(json!({"content":"ok"}), "stop"));
        let (engine, server, req) = scripted(streams);
        let path = engine.models_store().path();
        let config = std::fs::read_to_string(path).unwrap();
        std::fs::write(path, format!("{config}context_window=4096\n")).unwrap();
        let paper = format!("{}\n", "文".repeat(100)).repeat(35);
        std::fs::write(req.workspace.as_ref().unwrap().join("paper.txt"), paper).unwrap();
        let events = run(&engine, req, true);
        assert!(matches!(events.last(), Some(Event::Done { .. })));
        let requests = server.requests.lock().unwrap();
        let first = requests[1]["messages"][3]["content"].as_str().unwrap();
        assert!(first.contains("Next offset=") && !first.contains("\n29:"));
        assert_eq!(requests.len(), 8);
        assert!(requests.iter().all(|body| body["tools"].is_array()));
    }

    #[test]
    fn a_stricter_server_gets_smaller_pages_without_repeating_the_tool() {
        let (engine, server, req) = scripted(vec![
            read_batch(&[(1, 100)]),
            "REFUSED maximum context length".into(),
            "REFUSED maximum context length".into(),
            answer(json!({"content":"ok"}), "stop"),
        ]);
        let paper = format!("{}\n", "a".repeat(90)).repeat(100);
        std::fs::write(req.workspace.as_ref().unwrap().join("paper.txt"), paper).unwrap();
        let events = run(&engine, req, true);
        assert_eq!(events.iter().filter(|e| matches!(e, Event::NeedsApproval(_))).count(), 1);
        assert!(matches!(events.last(), Some(Event::Done { .. })));
        let requests = server.requests.lock().unwrap();
        let size = |i: usize| requests[i]["messages"][3]["content"].as_str().unwrap().len();
        assert!(size(1) > size(2) && size(2) > size(3));
    }

    #[test]
    fn forty_productive_tool_rounds_leave_one_text_only_answer() {
        let mut streams: Vec<_> = (1..=40).map(|line| read_batch(&[(line, 1)])).collect();
        streams.push(answer(json!({"content":"I reviewed 40 lines."}), "stop"));
        let (engine, server, req) = scripted(streams);
        std::fs::write(req.workspace.as_ref().unwrap().join("paper.txt"), "a\n".repeat(40)).unwrap();
        let events = run(&engine, req, true);
        assert!(matches!(events.last(), Some(Event::Done { note }) if note.contains("Tool step limit")));
        assert!(events.contains(&Event::Text("I reviewed 40 lines.".into())));
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 41);
        assert!(requests[36]["messages"].to_string().contains("Four tool rounds remain"));
        assert!(requests[39]["tools"].is_array());
        assert!(requests[40].get("tools").is_none());
    }

    #[test]
    fn a_tool_call_after_the_read_limit_is_not_executed() {
        let mut streams = vec![read_batch(&[(1, 1)]); 5];
        streams.push(tool("write", json!({"path":"extra","content":"unexpected"})));
        let (engine, server, req) = scripted(streams);
        let dir = req.workspace.clone().unwrap();
        std::fs::write(dir.join("paper.txt"), "line").unwrap();
        let events = run(&engine, req, true);
        assert!(matches!(events.last(), Some(Event::Failed(_))));
        assert!(!dir.join("extra").exists());
        assert_eq!(events.iter().filter(|e| matches!(e, Event::NeedsApproval(_))).count(), 5);
        assert_eq!(server.requests.lock().unwrap().len(), 6);
    }

    #[test]
    fn repeated_failures_stop_early_and_a_denial_is_only_asked_once() {
        for name in ["unknown", "write"] {
            let (engine, server, req) = scripted(vec![tool(name, json!({"path":"a","content":"x"})); 40]);
            let events = run(&engine, req, false);
            let asks = events.iter().filter(|e| matches!(e, Event::NeedsApproval(_))).count();
            assert_eq!(asks, usize::from(name == "write"));
            assert!(matches!(events.last(), Some(Event::Failed(_))));
            let requests = server.requests.lock().unwrap();
            assert_eq!(requests.len(), 3);
            assert!(
                requests[2]["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .contains("different")
            );
        }
    }

    #[test]
    fn changing_the_arguments_breaks_the_failure_streak() {
        let missing = |file| tool("read", json!({"path":file}));
        let (engine, _, req) =
            scripted(vec![missing("one"), missing("one"), missing("two"), answer(json!({"content":"done"}), "stop")]);
        assert!(matches!(run(&engine, req, true).last(), Some(Event::Done { .. })));
    }

    #[test]
    fn stale_partial_read_protects_later_turn_and_rereading_allows_write() {
        let read = tool("read", json!({"path":"note","limit":1}));
        let write = tool("write", json!({"path":"note","content":"updated"}));
        let done = answer(json!({"content":"done"}), "stop");
        let (engine, server, mut req) =
            scripted(vec![read.clone(), done.clone(), write.clone(), done.clone(), read, write, done]);
        let file = req.workspace.as_ref().unwrap().join("note");
        std::fs::write(&file, "a\nb").unwrap();
        let first = run(&engine, req.clone(), true);
        req.resume = first
            .iter()
            .find_map(|e| if let Event::Started { session, .. } = e { Some(session.clone()) } else { None });
        std::fs::write(&file, "a\nc").unwrap();
        let events = run(&engine, req.clone(), true);
        assert!(
            events
                .iter()
                .any(|e| matches!(e,Event::ToolResult{failed:true,output,..} if output.contains("Stale read"))),
            "{events:?}"
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "a\nc");
        run(&engine, req, true);
        assert_eq!(std::fs::read_to_string(file).unwrap(), "updated");
        assert!(!server.requests.lock().unwrap().iter().any(|r| r.to_string().contains("_wnk_versions")));
    }

    #[test]
    fn independent_approved_reads_overlap_and_keep_call_order() {
        use crate::tools::{ToolContext, ToolOutcome, ToolPlan};
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Reader(AtomicUsize);
        impl AgentTool for Reader {
            fn name(&self) -> &str {
                "peek"
            }
            fn description(&self) -> &str {
                "read a snapshot"
            }
            fn parameters(&self) -> Value {
                json!({})
            }
            fn parallel_read(&self) -> bool {
                true
            }
            fn describe(&self, _: &Value, workspace: &std::path::Path) -> ToolPlan {
                ToolPlan { action: Action::Read(vec![workspace.into()]), summary: "peek".into(), detail: String::new() }
            }
            fn execute(&self, args: &Value, _: &ToolContext<'_>) -> ToolOutcome {
                self.0.fetch_add(1, Ordering::SeqCst);
                let start = std::time::Instant::now();
                while self.0.load(Ordering::SeqCst) < 2 && start.elapsed() < Duration::from_secs(2) {
                    std::thread::yield_now()
                }
                ToolOutcome { failed: self.0.load(Ordering::SeqCst) != 2, output: args.to_string() }
            }
        }
        let reads = (0..2)
            .map(|i| json!({"index":i,"id":i.to_string(),"function":{"name":"peek","arguments":i.to_string()}}))
            .collect::<Vec<_>>();
        let (engine, server, req) = scripted(vec![
            answer(json!({"tool_calls":reads}), "tool_calls"),
            answer(json!({"content":"done"}), "stop"),
        ]);
        // A hook is around each of the reads, and they still overlap.
        struct Count(Arc<AtomicUsize>);
        impl crate::turn::hooks::ToolHook for Count {
            fn after(
                &self,
                call: &crate::turn::hooks::HookCall<'_>,
                _: &ToolOutcome,
            ) -> anyhow::Result<Option<String>> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(Some(format!("seen {}", call.args)))
            }
        }
        let seen = Arc::new(AtomicUsize::new(0));
        let engine = engine.with_tools(vec![Box::new(Reader(AtomicUsize::new(0)))]).with_hook(Count(seen.clone()));
        let events = run(&engine, req, true);
        assert_eq!(seen.load(Ordering::SeqCst), 2);
        let sent = server.requests.lock().unwrap()[1]["messages"].to_string();
        assert!(
            sent.contains("Hook feedback for peek (0): seen 0") && sent.contains("Hook feedback for peek (1): seen 1")
        );
        let results = events
            .iter()
            .filter_map(|e| match e {
                Event::ToolResult { id, failed: false, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(results, ["0", "1"], "{events:?}");
    }

    #[test]
    fn reasoning_content_is_only_echoed_in_the_current_turn() {
        let first = answer(
            json!({"reasoning_content":"private","tool_calls":[{"id":"a","function":{"name":"list","arguments":"{}"}}]}),
            "tool_calls",
        );
        let done = answer(json!({"content":"done"}), "stop");
        let (engine, server, mut req) = scripted(vec![first, done.clone(), done]);
        let events = run(&engine, req.clone(), true);
        let session = events
            .iter()
            .find_map(|event| if let Event::Started { session, .. } = event { Some(session.clone()) } else { None })
            .unwrap();
        req.resume = Some(session);
        run(&engine, req, true);
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests[1]["messages"][2]["reasoning_content"], "private");
        assert!(!requests[2].to_string().contains("private"));
    }

    #[test]
    fn it_checks_streams_runs_approved_tools_and_resumes_the_exact_prefix() {
        let dir = crate::test_temp::path("agent-e2e");
        std::fs::create_dir_all(&dir).unwrap();
        // As the disk has it: on macOS the temporary folder is reached through a link.
        #[cfg(unix)]
        let dir = dir.canonicalize().unwrap();

        let step1 = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"<think>write note</think>\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"write\",\"arguments\":\"{\\\"path\\\":\\\"note.txt\\\",\\\"content\\\":\\\"hello vllm\\\"}\"}}]}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":300,\"completion_tokens\":40,\"total_tokens\":340}}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string();
        let step2 = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"verified\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Created note.txt.\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":420,\"completion_tokens\":10,\"total_tokens\":430}}\n\n",
            "data: [DONE]\n\n"
        )
        .to_string();
        let turn2 = concat!("data: {\"choices\":[{\"delta\":{\"content\":\"Still here.\"}}]}\n\n", "data: [DONE]\n\n")
            .to_string();

        let transport = Arc::new(ScriptedTransport::new(vec![step1, step2, turn2]));
        let models_file = dir.join("models.toml");
        let engine = Engine::new(ModelsStore::at(&models_file), ThreadStore::at(dir.join("threads")))
            .with_transport(transport.clone());
        // Nothing written yet: not ready, and it says of which file.
        assert!(!engine.is_ready());
        assert!(engine.check().unwrap_err().contains("models.toml"));
        std::fs::write(
            &models_file,
            "[providers.vllm]\nbase_url = \"http://127.0.0.1:8000/v1\"\n\n[[providers.vllm.models]]\nid = \"Qwen/Qwen3-Coder\"\ncontext_window = 16384\nextra_body = { top_k = 15 }\n",
        )
        .unwrap();
        assert!(engine.is_ready());
        assert_eq!(engine.context_window(None), Some(16_384));
        assert_eq!(engine.check().unwrap(), "1 model · connected");
        assert_eq!(engine.choices()[0].key, "vllm/Qwen/Qwen3-Coder");

        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();

        let run = |prompt: &str, resume: Option<String>| {
            let (tx, rx) = mpsc::channel();
            let req = Request {
                prompt: prompt.to_string(),
                workspace: Some(work.clone()),
                resume,
                persona: "You are Reviewer.".into(),
                ..Request::default()
            };
            let handle = engine.start(req, Box::new(move |ev| drop(tx.send(ev))));
            let mut seen = Vec::new();
            while let Ok(ev) = rx.recv_timeout(Duration::from_secs(10)) {
                if let Event::NeedsApproval(ask) = &ev {
                    assert_eq!(ask.action, Action::Write(vec![work.join("note.txt")]));
                    handle.answer(&ask.id, true);
                }
                let done = matches!(ev, Event::Done { .. } | Event::Failed(_));
                seen.push(ev);
                if done {
                    break;
                }
            }
            seen
        };

        let first = run("Make note.txt", None);
        assert!(matches!(first.last(), Some(Event::Done { .. })), "{first:?}");
        assert_eq!(std::fs::read_to_string(work.join("note.txt")).unwrap(), "hello vllm");
        assert!(first.contains(&Event::Thinking("write note".into())), "{first:?}");
        assert!(first.contains(&Event::Context { tokens: 430 }), "{first:?}");
        let used: u64 = first
            .iter()
            .filter_map(|event| match event {
                Event::Usage(used) => used.tokens.total,
                _ => None,
            })
            .sum();
        assert_eq!(used, 770);
        let session = first
            .iter()
            .find_map(|e| match e {
                Event::Started { session, model } => {
                    assert_eq!(model, "vllm/Qwen/Qwen3-Coder");
                    Some(session.clone())
                }
                _ => None,
            })
            .unwrap();

        let second = run("Follow up", Some(session.clone()));
        assert!(matches!(second.last(), Some(Event::Done { .. })), "{second:?}");

        // Verify the 3rd POST kept the exact prefix (`system`, `user`, `assistant/tool_calls`, `tool`, `assistant`).
        let sent = transport.requests.lock().unwrap();
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[2]["top_k"], json!(15));
        let msgs = sent[2]["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 6);
        assert_eq!(msgs[0]["role"], "system");
        assert!(msgs[0]["content"].as_str().unwrap().ends_with("You are Reviewer."));
        assert_eq!(msgs[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "call_1");
        drop(sent);

        // A session that goes takes its thread along.
        assert!(dir.join("threads").join(format!("{session}.jsonl")).is_file());
        engine.forget(&session);
        assert!(!dir.join("threads").join(format!("{session}.jsonl")).exists());
    }

    #[test]
    fn a_window_that_is_too_small_for_the_answer_asked_for_is_asked_for_less() {
        let dir = crate::test_temp::path("agent-window");
        std::fs::create_dir_all(dir.join("work")).unwrap();
        std::fs::write(
            dir.join("models.toml"),
            "[providers.vllm]
base_url = \"http://127.0.0.1:8000/v1\"

[[providers.vllm.models]]
id = \"qwen\"
context_window = 32768
max_tokens = 16384
",
        )
        .unwrap();
        let full = "REFUSED http://x/v1/chat/completions -> HTTP 400: This model's maximum context length is 32768 tokens. However, you requested 16384 output tokens and your prompt contains at least 16385 input tokens";
        let answer = "data: {\"choices\":[{\"delta\":{\"content\":\"Here.\"}}]}

data: [DONE]

";
        let ask = |streams: Vec<&str>| {
            let transport = Arc::new(ScriptedTransport::new(streams.into_iter().map(String::from).collect()));
            let engine = Engine::in_folder(&dir).with_transport(transport.clone());
            let (tx, rx) = mpsc::channel();
            let request = Request { prompt: "look".into(), workspace: Some(dir.join("work")), ..Request::default() };
            let _turn = engine.start(request, Box::new(move |event| drop(tx.send(event))));
            let mut seen = Vec::new();
            while let Ok(event) = rx.recv_timeout(Duration::from_secs(10)) {
                let over = matches!(event, Event::Done { .. } | Event::Failed(_));
                seen.push(event);
                if over {
                    break;
                }
            }
            let asked: Vec<u64> =
                transport.requests.lock().unwrap().iter().map(|body| body["max_tokens"].as_u64().unwrap()).collect();
            (seen, asked)
        };

        // Refused twice: half the answer is asked for each time, and then it is answered.
        let (seen, asked) = ask(vec![full, full, answer]);
        assert!(matches!(seen.last(), Some(Event::Done { .. })), "{seen:?}");
        assert_eq!(asked, [16_384, 8_192, 4_096]);
        // Refused however little is asked for, with nothing to fold away: it says why.
        let (seen, asked) = ask(vec![full; 8]);
        assert!(matches!(seen.last(), Some(Event::Failed(why)) if why.contains("maximum context length")), "{seen:?}");
        assert_eq!(asked.last(), Some(&256));
        // Anything else a server refuses with is said at once.
        let (seen, asked) = ask(vec!["REFUSED HTTP 401: no key"]);
        assert!(matches!(seen.last(), Some(Event::Failed(why)) if why.contains("401")) && asked.len() == 1, "{seen:?}");
    }

    #[test]
    fn a_tool_that_was_refused_is_not_run_and_a_stopped_turn_says_no_more() {
        let dir = crate::test_temp::path("agent-refuse");
        std::fs::create_dir_all(dir.join("work")).unwrap();
        let call = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"write\",\"arguments\":\"{\\\"path\\\":\\\"no.txt\\\",\\\"content\\\":\\\"x\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let answer = "data: {\"choices\":[{\"delta\":{\"content\":\"Understood.\"}}]}\n\ndata: [DONE]\n\n";
        let transport = Arc::new(ScriptedTransport::new(vec![call.into(), answer.into(), call.into()]));
        let models_file = dir.join("models.toml");
        std::fs::write(
            &models_file,
            "[providers.vllm]\nbase_url = \"http://127.0.0.1:8000/v1\"\n\n[[providers.vllm.models]]\nid = \"Qwen/Qwen3-Coder\"\n",
        )
        .unwrap();
        let engine = Engine::new(ModelsStore::at(&models_file), ThreadStore::at(dir.join("threads")))
            .with_transport(transport.clone());
        let request = |resume| Request {
            prompt: "write".into(),
            workspace: Some(dir.join("work")),
            resume,
            ..Request::default()
        };

        // Refused: the model is told so, nothing is written, and the turn goes on to its end.
        let (tx, rx) = mpsc::channel();
        let turn = engine.start(request(None), Box::new(move |ev| drop(tx.send(ev))));
        let mut seen = Vec::new();
        while let Ok(ev) = rx.recv_timeout(Duration::from_secs(10)) {
            if let Event::NeedsApproval(ask) = &ev {
                turn.answer(&ask.id, false);
            }
            let done = matches!(ev, Event::Done { .. } | Event::Failed(_));
            seen.push(ev);
            if done {
                break;
            }
        }
        assert!(matches!(seen.last(), Some(Event::Done { .. })), "{seen:?}");
        assert!(seen.iter().any(|ev| matches!(ev, Event::ToolResult { failed: true, .. })), "{seen:?}");
        assert!(!dir.join("work").join("no.txt").exists());
        let session = seen.iter().find_map(|ev| match ev {
            Event::Started { session, .. } => Some(session.clone()),
            _ => None,
        });

        // Stopped while it waits for an answer: nothing more is said, and
        // the thread it left can still be read.
        let (tx, rx) = mpsc::channel();
        let turn = engine.start(request(session.clone()), Box::new(move |ev| drop(tx.send(ev))));
        let mut seen = Vec::new();
        while let Ok(ev) = rx.recv_timeout(Duration::from_secs(2)) {
            if matches!(ev, Event::NeedsApproval(_)) {
                turn.stop();
            }
            seen.push(ev);
        }
        assert!(matches!(seen.last(), Some(Event::NeedsApproval(_))), "{seen:?}");
        assert!(!dir.join("work").join("no.txt").exists());
        let mut left = ThreadStore::at(dir.join("threads")).load(&session.unwrap()).unwrap();
        assert!(threads::mend(&mut left), "the call that got no result is given one");
    }
}
