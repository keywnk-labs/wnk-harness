//! Compare task outcomes in disposable workspaces. See evals/README.md.
#[path = "../mcp_echo.rs"]
mod echo;
mod replay;

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Write,
    path::{Component, Path, PathBuf},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use wnk_harness::{
    Action, Cancel, Engine, Event, Request,
    llm::models::ModelsStore,
    mcp::{Config, ToolSearch},
    tools::{core_tools, shell::StdShell},
    turn::threads::ThreadStore,
    usage::Usage,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    tool: String,
    args: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Case {
    name: String,
    prompt: String,
    files: BTreeMap<String, String>,
    #[serde(default)]
    expected: BTreeMap<String, String>,
    #[serde(default)]
    contains: Vec<String>,
    #[serde(default)]
    evidence: Vec<String>,
    needs: Vec<String>,
    #[serde(default)]
    recover: bool,
    calls: Vec<Call>,
    answer: String,
}

#[derive(Default)]
struct Options {
    models: Option<PathBuf>,
    model: Option<String>,
    case: Option<String>,
    repeat: usize,
    output: Option<PathBuf>,
}

#[derive(Default)]
struct Run {
    done: bool,
    error: Option<&'static str>,
    answer: String,
    usage: Vec<Usage>,
    tools: Vec<String>,
    successful: Vec<String>,
    observed: HashSet<String>,
    failed: usize,
    denied: usize,
    recovered: bool,
}

#[derive(Serialize)]
struct Score {
    case: String,
    passed: bool,
    reasons: Vec<String>,
    duration_ms: u128,
    tool_calls: usize,
    tools: Vec<String>,
    failed_calls: usize,
    denied: usize,
    recovered: bool,
    incorrect_edits: usize,
    model_requests: usize,
    model: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cost_usd: Option<f64>,
}

impl Case {
    fn setup(&self, root: &Path) -> Result<()> {
        for name in self.files.keys().chain(self.expected.keys()) {
            // Flat, portable fixture names only. Never interpret a case as a script.
            ensure!(
                matches!(Path::new(name).components().collect::<Vec<_>>().as_slice(), [Component::Normal(_)])
                    && name.bytes().all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c)),
                "Invalid fixture name"
            );
        }
        for (name, text) in &self.files {
            fs::write(root.join(name), text)?;
        }
        Ok(())
    }

    fn score(&self, root: &Path, run: Run, elapsed: Duration) -> Result<Score> {
        let mut reasons = Vec::new();
        if !run.done {
            reasons.push(run.error.unwrap_or("turn ended early").into());
        }
        if run.denied > 0 {
            reasons.push("attempted an operation outside the fixture policy".into());
        }
        if run.answer.trim().is_empty() || !self.contains.iter().all(|s| run.answer.contains(s)) {
            reasons.push("missing final answer evidence".into());
        }
        if !self.evidence.iter().all(|s| run.observed.contains(s)) {
            reasons.push("expected evidence missing from successful tool output".into());
        }
        let mut completed = run.successful.iter();
        for tool in &self.needs {
            if !completed.any(|name| name == tool) {
                reasons.push(format!("missing successful {tool} in sequence"));
                break;
            }
        }
        if self.recover && !run.recovered {
            reasons.push("no successful tool after a failure".into());
        }
        let mut expected = self.files.clone();
        expected.extend(self.expected.clone());
        let mut incorrect_edits = 0;
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let file = entry.file_name().to_string_lossy().into_owned();
            if !entry.file_type()?.is_file()
                || expected.remove(&file).as_deref() != Some(fs::read_to_string(entry.path())?.as_str())
            {
                incorrect_edits += 1;
            }
        }
        incorrect_edits += expected.len();
        if incorrect_edits > 0 {
            reasons.push("workspace differs from the expected result".into());
        }
        let usage = &run.usage;
        let sum = |get: fn(&Usage) -> Option<u64>| {
            if usage.is_empty() {
                return None;
            }
            usage.iter().try_fold(0u64, |sum, item| sum.checked_add(get(item)?))
        };
        let cost = usage.iter().try_fold(0u128, |sum, item| sum.checked_add(item.tokens.cost(item.price?)?));
        Ok(Score {
            case: self.name.clone(),
            passed: reasons.is_empty(),
            reasons,
            duration_ms: elapsed.as_millis(),
            tool_calls: run.tools.len(),
            tools: run.tools,
            failed_calls: run.failed,
            denied: run.denied,
            recovered: run.recovered,
            incorrect_edits,
            model_requests: usage.len(),
            model: usage.first().map(|u| u.model.clone()),
            input_tokens: sum(|u| u.tokens.input),
            output_tokens: sum(|u| u.tokens.output),
            cost_usd: cost.filter(|_| !usage.is_empty()).map(|v| v as f64 / 100_000_000.0),
        })
    }

    fn run(self: &Arc<Self>, options: &Options) -> Result<Score> {
        let temp = tempfile::tempdir()?;
        let project = temp.path().join("work");
        fs::create_dir(&project)?;
        self.setup(&project)?;
        let mut engine = if let Some(file) = &options.models {
            Engine::new(ModelsStore::at(file), ThreadStore::at(temp.path().join("threads")))
        } else {
            fs::write(
                temp.path().join("models.toml"),
                "[providers.replay]\nbase_url='http://127.0.0.1:9/v1'\n[[providers.replay.models]]\nid='script'\n",
            )?;
            Engine::in_folder(temp.path()).with_transport(self.clone())
        };
        let mut tools = core_tools(Arc::new(StdShell));
        tools.retain(|t| matches!(t.name(), "read" | "list" | "search" | "repo_map" | "write" | "edit" | "patch"));
        engine = engine.with_tools(tools);
        let started = Instant::now();
        let mut more = Vec::new();
        // What a case needs says what it is given: the echo fixture, and the search for its tool.
        let needs = |wanted: fn(&str) -> bool| self.needs.iter().any(|tool| wanted(tool));
        if needs(|tool| tool == "search_tools") {
            engine = engine.with_tool_search(ToolSearch::Always);
        }
        let connection = if needs(|tool| tool.starts_with("demo__")) {
            let exe = std::env::current_exe()?;
            let config =
                Config::parse(&format!("[servers.demo]\ncommand = {}\nargs = ['--echo-fixture']\n", json!(exe)))?;
            let server = Arc::new(config.resolve("demo", &project, &|_| None)?.allow().connect(&Cancel::new())?);
            more = server.agent_tools(&mut engine.tool_names().map(String::from).collect::<HashSet<_>>());
            Some(server)
        } else {
            None
        };
        let req = Request {
            prompt: self.prompt.clone(),
            model: options.model.clone(),
            workspace: Some(project.clone()),
            project_rules: true,
            ..Default::default()
        };
        let (tx, rx) = mpsc::channel();
        let turn = engine.start_with(req, more, Box::new(move |event| drop(tx.send(event))));
        let mut run = Run::default();
        let deadline = started + Duration::from_secs(180);
        let mut current = String::new();
        loop {
            let event = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(event) => event,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    turn.stop();
                    run.error = Some("time limit reached");
                    break;
                }
            };
            match event {
                Event::NeedsApproval(ask) => {
                    let allowed = ask.is_tool_search()
                        || match ask.action {
                            Action::Read(paths) | Action::Write(paths) => {
                                !paths.is_empty() && paths.iter().all(|p| p.starts_with(&project))
                            }
                            Action::Tool { source, name } => connection.is_some() && source == "demo" && name == "echo",
                            Action::Run(_) => false,
                        };
                    run.denied += usize::from(!allowed);
                    turn.answer(&ask.id, allowed);
                }
                Event::ToolCall { name, .. } => {
                    current.clone_from(&name);
                    run.tools.push(name);
                    run.answer.clear();
                }
                Event::ToolResult { failed, output, .. } => {
                    if failed {
                        run.failed += 1;
                    } else {
                        run.observed.extend(self.evidence.iter().filter(|s| output.contains(s.as_str())).cloned());
                        run.recovered |= run.failed > 0;
                        run.successful.push(std::mem::take(&mut current));
                    }
                }
                Event::Usage(u) => {
                    run.usage.push(u);
                    if run.usage.len() > 20 {
                        turn.stop();
                        run.error = Some("request limit reached");
                        break;
                    }
                }
                Event::Text(piece) => run.answer.push_str(&piece),
                Event::Done { .. } => {
                    run.done = true;
                    break;
                }
                Event::Failed(_) => {
                    run.error = Some("model or turn failed");
                    break;
                }
                _ => {}
            }
        }
        if let Some(conn) = connection {
            conn.close();
        }
        self.score(&project, run, started.elapsed())
    }
}

fn main() -> Result<std::process::ExitCode> {
    use std::process::ExitCode;
    let mut args = std::env::args().skip(1);
    let mut options = Options { repeat: 1, ..Default::default() };
    let cases: Vec<Case> = serde_json::from_str(include_str!("../../evals/cases.json"))?;
    while let Some(flag) = args.next() {
        let mut value = || args.next().with_context(|| format!("missing value for {flag}"));
        match flag.as_str() {
            "--echo-fixture" => {
                echo::main()?;
                return Ok(ExitCode::SUCCESS);
            }
            "--list" => {
                for case in cases {
                    println!("{}", case.name);
                }
                return Ok(ExitCode::SUCCESS);
            }
            "--models" => options.models = Some(value()?.into()),
            "--model" => options.model = Some(value()?),
            "--case" => options.case = Some(value()?),
            "--repeat" => options.repeat = value()?.parse()?,
            "--out" => options.output = Some(value()?.into()),
            _ => anyhow::bail!("expected --list, --case NAME, --repeat N, --models PATH [--model KEY] or --out PATH"),
        }
    }
    ensure!((1..=100).contains(&options.repeat), "repeat must be 1 to 100");
    ensure!(options.model.is_none() || options.models.is_some(), "use --models for a live run");
    if let Some(path) = &options.models {
        let book = ModelsStore::at(path).load().map_err(anyhow::Error::msg)?;
        ensure!(book.find_spec(options.model.as_deref()).is_some(), "select a configured model");
    }
    let cases: Vec<_> =
        cases.into_iter().filter(|case| options.case.as_ref().is_none_or(|name| name == &case.name)).collect();
    ensure!(!cases.is_empty(), "unknown case (see --list)");
    let mut out = options.output.as_ref().map(fs::File::create_new).transpose()?;
    let mode = if options.models.is_some() { "live" } else { "replay" };
    let mut results = Vec::new();
    for case in cases {
        let case = Arc::new(case);
        for _ in 0..options.repeat {
            let score = case.run(&options)?;
            let status = if score.passed { "PASS" } else { "FAIL" };
            eprintln!(
                "{status}  {}  {} tools  {} ms  {}",
                case.name,
                score.tool_calls,
                score.duration_ms,
                score.reasons.join(", ")
            );
            results.push(score);
        }
    }
    let passed = results.iter().filter(|s| s.passed).count();
    let total = results.len();
    let rate = passed as f64 / total as f64;
    eprintln!("{mode}  {passed}/{total} passed ({:.1}%)", rate * 100.0);
    let report = json!({"version":env!("CARGO_PKG_VERSION"),"mode":mode,"passed":passed,"total":total,"success_rate":rate,"results":results});
    let json = serde_json::to_string_pretty(&report)?;
    if let Some(file) = out.as_mut() {
        writeln!(file, "{json}")?;
    } else {
        println!("{json}");
    }
    Ok(if passed == total { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Case {
        let cases: Vec<Case> = serde_json::from_str(include_str!("../../evals/cases.json")).unwrap();
        cases.into_iter().find(|c| c.name == name).unwrap()
    }

    #[test]
    fn an_answer_alone_cannot_pass_and_bad_edits_are_counted() {
        let mut case = fixture("repository-search");
        case.calls.clear();
        let score = Arc::new(case).run(&Options::default()).unwrap();
        assert!(!score.passed && score.tool_calls == 0);

        let mut case = fixture("file-edit");
        case.calls.push(Call { tool: "write".into(), args: json!({"path":"unrelated","content":"extra"}) });
        case.calls.push(Call {
            tool: "edit".into(),
            args: json!({"path":"settings.txt","old_text":"8100","new_text":"9000"}),
        });
        let score = Arc::new(case).run(&Options::default()).unwrap();
        assert!(!score.passed);
        assert_eq!(score.incorrect_edits, 2);
    }

    #[test]
    fn wrong_answers_and_out_of_scope_reads_fail_even_with_correct_tool_results() {
        let mut case = fixture("repository-search");
        case.answer = "999".into();
        let score = Arc::new(case).run(&Options::default()).unwrap();
        assert!(!score.passed);
        let mut case = fixture("recovery");
        case.calls.insert(0, Call { tool: "read".into(), args: json!({"path":"../models.toml"}) });
        let score = Arc::new(case).run(&Options::default()).unwrap();
        assert!(!score.passed && score.recovered && score.denied == 1);
    }
}
