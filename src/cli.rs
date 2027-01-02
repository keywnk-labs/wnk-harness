//! The `wnk-harness` command: the agent in a terminal, with nobody hosting it.
//!
//! ```text
//! wnk-harness "fix the failing test"        one turn, then it ends
//! wnk-harness                               a conversation: a turn a line
//! wnk-harness --models ./models.toml --check
//! ```
//!
//! What it is told at its start is where a host would otherwise say:
//! `--home` (one folder for everything), or `--models` and `--threads` each.
//! The CLI applies its permission mode to each tool approval.

mod git;
mod hooks;
mod input;
mod json;
mod mcp;
mod permissions;
pub use permissions::Mode;
use permissions::{Decision, Grants, Policy};
mod sessions;
mod skills;
mod usage;

pub use mcp::Operation as McpCommand;

use std::io::{BufRead, Write};
use std::path::PathBuf;

use crate::llm::models::{self, ModelsStore};
use crate::turn::threads::ThreadStore;
use crate::util::cut;
use crate::{Engine, Event, Lang, Request, default_home};
use input::{Keyboard, Steering};

/// Characters of what a failed tool said that are shown.
const FAILED_OUTPUT_MAX: usize = 600;

pub const USAGE: &str = "\
Wnk Harness runs coding agents against OpenAI-compatible model servers.

Usage: wnk-harness [options] [prompt]

  With a prompt it runs one turn. Without one it reads prompts from the
  terminal, a turn a line, in one conversation (or one prompt from a pipe).

Where its files are:
      --home <dir>       models.toml, threads/, skills/, mcp/ and usage/ in this folder
                         (default: $WNK_HARNESS_HOME, else ~/.wnk-harness)
      --models <file>    the models.toml to read, wherever --home is
      --threads <dir>    the folder conversations are kept in

A turn:
  -m, --model <key>      provider/model-id (default: the one of models.toml)
  -C, --cwd <dir>        the folder it works in (default: this one)
  -r, --resume <thread>  go on with a conversation (its name is printed as it starts)
      --mode <name>      default, read-only, plan or auto-edit
  -y, --yes              run every tool without asking
      --allow-subagent-edits  allow explicit edit-mode delegation in this run
      --permissions <file>  use trusted allow, ask and deny rules
      --sandbox <name>   job (Windows), bwrap (Linux) or off
      --lsp <file>       report diagnostics after saving files
      --hooks <file>     run trusted tool and Stop hooks from this TOML file
      --skill <name>     load this skill for each turn (repeatable)
      --trust-project-skills  include .agents/skills under -C or the current directory
      --trust-project-mcp  include .mcp.json under -C or the current directory
      --tool-search <mode>  load MCP schemas on demand: auto (default), always or off
      --shared-skills    include ~/.agents/skills
      --output-format <text|stream-json>  write one JSON event per line in headless mode
      --max-budget-usd <amount>  stop at the reported cost limit for this turn
      --thinking         show what the model thinks
      --lang <en|zh-TW>  the language of its errors and notes

Instead of a turn:
      --mcp-init         create a commented mcp/mcp.toml if missing
      --mcp-list         list configured servers offline
      --mcp-test <name>  connect and list tools without invoking them
      --mcp-tools [name] show tools from one server or all enabled servers
      --skills           list available skills offline
      --usage [scope]    show usage offline (all, today, week, month, models; --resume filters)
      --repo-map [query] list project files and symbols under -C (default: here)
      --compact          summarize old turns in --resume using the model
      --plan             show the last plan for --resume
      --continue         resume unfinished steps in --resume
      --checkpoints      list saved file changes for --resume
      --rollback         undo the latest change for --resume under -C
      --tree             list saved conversations and show --resume's turns
      --fork <turn>      branch from --resume after turn N and print the new ID
      --check            verify --model or the default against the provider's list
      --list-models      the models that can be asked for
      --init             write a models.toml to fill in, and say where it is
  -h, --help
  -V, --version

In a conversation:
  /mcp [list|reload]    show configured servers and last results or refresh settings
  /mcp test <name>      verify one server
  /mcp tools [name]     inspect the available tools
  /mcp login <name> [client-id]  sign in to an HTTP server for this session
  /mcp logout <name>    forget the server's OAuth credentials
  /mcp enable <name>    enable a server for this CLI session
  /mcp disable <name>   disable a server for this CLI session
  /skills               list enabled skills and their sources
  /skill <name> <task>  use a skill for this task
  /usage, /cost         show this thread's usage and estimated cost
  /usage <scope>        across threads: today, week, month, models, all
  /context              last reported conversation size and window
  /repo-map [query]     inspect files and symbols locally
  /compact              summarize earlier work with the model
  /mode [name]          show or change the permission mode
  /plan                 show progress or the latest proposal
  /approve-plan         leave plan mode and start the reviewed proposal in default mode
  /continue             continue unfinished steps
  /checkpoints          list saved file changes
  /rollback             undo the latest change in this conversation
  /tree [id]            inspect completed turns (defaults to the current session)
  /fork <turn>          continue on a new branch after turn N, starting at 1
  /switch <id>          continue in another conversation
  /exit                 leave the terminal

During a turn:
  /steer <text>         add instructions to this turn (or type a plain line)
  /status               show elapsed time and pending instructions
  /answer <text>        answer a question with exactly this text (a number, or text that begins with /)
  /stop                 cancel the turn and return to the prompt
";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    pub home: Option<PathBuf>,
    pub models: Option<PathBuf>,
    pub threads: Option<PathBuf>,
    pub model: Option<String>,
    pub cwd: Option<PathBuf>,
    pub resume: Option<String>,
    pub mode: Mode,
    pub yes: bool,
    pub thinking: bool,
    pub stream_json: bool,
    pub budget: Option<u128>,
    pub lsp: Option<PathBuf>,
    pub hooks: Option<PathBuf>,
    pub permissions: Option<PathBuf>,
    pub sandbox: bool,
    pub allow_subagent_edits: bool,
    pub skills: Vec<String>,
    pub trust_project_skills: bool,
    pub trust_project_mcp: bool,
    pub tool_search: crate::mcp::ToolSearch,
    pub shared_skills: bool,
    pub lang: Option<Lang>,
    /// Empty: prompts are read.
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub options: Options,
    pub what: What,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum What {
    Help,
    Version,
    Check,
    ListModels,
    Init,
    RepoMap(String),
    Usage(String),
    Skills,
    Mcp(McpCommand),
    Local(Local),
    Continue,
    Tree,
    Fork(usize),
    Run,
}

pub use crate::turn::commands::Local;

impl What {
    /// Whether it may ask the user, or be stopped and steered. At a terminal the keyboard is
    /// read for such a command, and left to the shell for any other.
    pub fn takes_input(&self) -> bool {
        match self {
            Self::Run | Self::Continue => true,
            Self::Mcp(command) => command.connects(),
            _ => false,
        }
    }
}

impl Local {
    fn run(
        self,
        engine: &Engine,
        id: Option<&str>,
        options: &Options,
        notes: &mut dyn Write,
    ) -> anyhow::Result<String> {
        let id = id.ok_or_else(|| anyhow::anyhow!("Select a conversation with --resume <id>"))?;
        let mut meter = usage::Meter::begin();
        let result = self.execute(
            engine,
            id,
            options.model.as_deref(),
            options.cwd.as_deref().unwrap_or_else(|| std::path::Path::new(".")),
            None,
            &mut |event| {
                if let Event::Usage(used) = event {
                    meter.requests.push(used);
                }
            },
        );
        meter.finish(id, &options.home(), notes)?;
        result
    }
}

/// Read a command line (without the name of the program).
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
    let mut args = args.into_iter();
    let (mut options, mut what, mut words) = (Options::default(), What::Run, Vec::new());
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or_else(|| format!("{name} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => return Ok(Command { options: Options::default(), what: What::Help }),
            "-V" | "--version" => return Ok(Command { options: Options::default(), what: What::Version }),
            "--check" | "--list-models" | "--init" | "--tree" | "--fork" | "--repo-map" | "--checkpoints"
            | "--rollback" | "--plan" | "--continue" | "--compact" | "--usage" | "--skills" | "--mcp-test"
            | "--mcp-list" | "--mcp-init" | "--mcp-tools"
                if what != What::Run =>
            {
                return Err("choose one command at a time".into());
            }
            "--repo-map" => what = What::RepoMap(String::new()),
            "--usage" => what = What::Usage(String::new()),
            "--skills" => what = What::Skills,
            "--mcp-init" => what = What::Mcp(McpCommand::Init),
            "--mcp-list" => what = What::Mcp(McpCommand::List),
            "--mcp-test" => what = What::Mcp(McpCommand::Test(value("--mcp-test")?)),
            "--mcp-tools" => what = What::Mcp(McpCommand::Tools(None)),
            "--skill" => options.skills.push(value("--skill")?),
            "--trust-project-skills" => options.trust_project_skills = true,
            "--trust-project-mcp" => options.trust_project_mcp = true,
            "--tool-search" => {
                use crate::mcp::ToolSearch;
                options.tool_search = match value("--tool-search")?.as_str() {
                    "auto" => ToolSearch::Auto,
                    "always" => ToolSearch::Always,
                    "off" => ToolSearch::Off,
                    _ => return Err("--tool-search expects auto, always or off".into()),
                };
            }
            "--shared-skills" => options.shared_skills = true,
            "--compact" => what = What::Local(Local::Compact),
            "--plan" => what = What::Local(Local::Plan),
            "--continue" => what = What::Continue,
            "--checkpoints" => what = What::Local(Local::Checkpoints),
            "--rollback" => what = What::Local(Local::Rollback),
            "--tree" => what = What::Tree,
            "--fork" => {
                let turn =
                    value("--fork")?.parse().ok().filter(|&n| n > 0).ok_or("--fork needs a positive turn number")?;
                what = What::Fork(turn);
            }
            "--check" => what = What::Check,
            "--list-models" => what = What::ListModels,
            "--init" => what = What::Init,
            "--mode" => options.mode = Mode::parse(&value("--mode")?)?,
            "-y" | "--yes" => options.yes = true,
            "--output-format" => {
                options.stream_json = match value("--output-format")?.as_str() {
                    "text" => false,
                    "stream-json" => true,
                    _ => return Err("--output-format expects text or stream-json".into()),
                }
            }
            "--max-budget-usd" => options.budget = Some(json::budget(&value("--max-budget-usd")?)?),
            "--thinking" => options.thinking = true,
            "--allow-subagent-edits" => options.allow_subagent_edits = true,
            "--permissions" => options.permissions = Some(value("--permissions")?.into()),
            "--sandbox" => {
                options.sandbox = match value("--sandbox")?.as_str() {
                    "off" => false,
                    "job" if cfg!(windows) => true,
                    "bwrap" if cfg!(target_os = "linux") => true,
                    _ => return Err("Choose job on Windows, bwrap on Linux or off".into()),
                }
            }
            "--lsp" => options.lsp = Some(value("--lsp")?.into()),
            "--hooks" => options.hooks = Some(value("--hooks")?.into()),
            "--home" => options.home = Some(value("--home")?.into()),
            "--models" => options.models = Some(value("--models")?.into()),
            "--threads" => options.threads = Some(value("--threads")?.into()),
            "-m" | "--model" => options.model = Some(value("--model")?),
            "-C" | "--cwd" => options.cwd = Some(value("--cwd")?.into()),
            "-r" | "--resume" => options.resume = Some(value("--resume")?),
            "--lang" => {
                options.lang = Some(match value("--lang")?.to_ascii_lowercase().as_str() {
                    "en" => Lang::En,
                    "zh-tw" | "zh_tw" | "zh" => Lang::ZhTw,
                    other => return Err(format!("--lang is en or zh-TW, not {other}")),
                });
            }
            // What follows is the prompt, whatever it starts with.
            "--" => words.extend(args.by_ref()),
            flag if flag.starts_with('-') && flag.len() > 1 => return Err(format!("unknown option {flag}")),
            _ => words.push(arg),
        }
    }
    match &mut what {
        What::Run => options.prompt = words.join(" "),
        What::RepoMap(query) | What::Usage(query) => *query = words.join(" "),
        What::Mcp(McpCommand::Tools(name)) if words.len() <= 1 => *name = words.pop(),
        What::Tree | What::Fork(_) | What::Local(_) | What::Continue | What::Skills | What::Mcp(_)
            if !words.is_empty() =>
        {
            return Err("this command does not take a prompt".into());
        }
        What::Fork(_) if options.resume.is_none() => return Err("--fork needs --resume <id>".into()),
        _ => {}
    }
    if (options.stream_json || options.budget.is_some()) && !matches!(what, What::Run | What::Continue) {
        return Err("Use --output-format stream-json and --max-budget-usd with a turn".into());
    }
    if let Some(conflict) = options.mode.conflict(&options) {
        return Err(conflict.into());
    }
    if options.mode.restricted()
        && (matches!(what, What::Local(Local::Rollback) | What::Continue)
            || matches!(&what, What::Mcp(op) if op.connects()))
    {
        return Err("this mode disables --continue, rollback and MCP connections".into());
    }
    Ok(Command { options, what })
}

impl Options {
    fn home(&self) -> PathBuf {
        self.home.clone().unwrap_or_else(default_home)
    }

    /// The folder a turn works in: that of `-C`, or the one the program was started in.
    fn workspace(&self) -> Option<PathBuf> {
        self.cwd.clone().or_else(|| std::env::current_dir().ok())
    }
}

pub fn engine(options: &Options) -> Engine {
    let home = options.home();
    let models = options.models.clone().unwrap_or_else(|| home.join(models::FILE));
    let threads = options.threads.clone().unwrap_or_else(|| home.join("threads"));
    let engine = Engine::new(ModelsStore::at(models), ThreadStore::at(threads))
        .with_subagent_edits(options.allow_subagent_edits)
        .with_budget(options.budget);
    if options.sandbox { engine.with_shell(std::sync::Arc::new(crate::tools::shell::SandboxShell)) } else { engine }
}

/// How a turn ended, for the conversation it ran in.
#[derive(Default)]
struct Ended {
    /// The thread it ran in, to go on with.
    session: Option<String>,
    failed: bool,
    /// The user asked to leave the terminal.
    exit: bool,
    /// An instruction that came too late for the turn: the prompt of the next one.
    late: Option<String>,
}

#[derive(Default)]
struct Session {
    mcp: mcp::Session,
    grants: Grants,
    rules: permissions::Rules,
    /// That of the run at first. `/mode` changes it.
    mode: Mode,
    proposal: Option<(String, crate::turn::plan::Plan)>,
}

impl Session {
    fn new(mode: Mode) -> Self {
        Self { mode, ..Self::default() }
    }

    fn change_mode(&mut self, mode: Mode, options: &Options) -> anyhow::Result<()> {
        if let Some(conflict) = mode.conflict(options) {
            anyhow::bail!("{conflict}. Restart without it to use this mode");
        }
        self.grants = Grants::default();
        self.proposal = None;
        if mode.restricted() {
            self.mcp.close();
        }
        self.mode = mode;
        Ok(())
    }
}

struct Turn<'a> {
    engine: &'a Engine,
    options: &'a Options,
    request: Request,
    /// A skill for this turn alone.
    skill: Option<String>,
}

impl Turn<'_> {
    /// Run it to its end: what the model says goes to `out`, everything about the turn (its
    /// thread, its tools, what is asked) to `notes`. `keyboard`: where it is answered and
    /// steered. Without one, decisions that require a question are denied.
    fn run(
        self,
        session: &mut Session,
        keyboard: Option<&Keyboard>,
        out: &mut dyn Write,
        notes: &mut dyn Write,
    ) -> std::io::Result<Ended> {
        let Self { engine, options, mut request, skill } = self;
        let Session { mcp, grants, mode, proposal, rules } = session;
        let mode = *mode;
        *proposal = None;
        let policy = Policy::new(options, mode, request.workspace.as_deref());
        let engine = engine.clone().with_user_input(keyboard.is_some()).with_tool_search(options.tool_search);
        // Asked now and taken once the skills and the connectors are there: git works meanwhile.
        let git = git::Status::begin(&request);
        let mut tools = match skills::prepare(options, skill, &mut request, notes) {
            Ok(tools) => tools,
            Err(error) => {
                writeln!(notes, "error: {error:#}")?;
                return Ok(Ended { failed: true, ..Ended::default() });
            }
        };
        let mut steering = Steering::new(keyboard);
        let connections = if mode.restricted() {
            Vec::new()
        } else {
            match mcp.discover(options, &mut steering, notes) {
                Ok(connected) => connected,
                Err(problem) => {
                    writeln!(notes, "MCP: {problem:#}")?;
                    Vec::new()
                }
            }
        };
        if steering.stopped {
            writeln!(notes, "{}", tr!("[Stopped]", "[已停止]"))?;
            return Ok(Ended { failed: true, exit: steering.exit, ..Default::default() });
        }
        if !connections.is_empty() {
            let mut taken = engine.tool_names().chain(tools.iter().map(|t| t.name())).map(String::from).collect();
            for connection in &connections {
                tools.extend(connection.agent_tools(&mut taken));
            }
        }
        git.include(&mut request);
        let mut meter = usage::Meter::begin();
        let (sink, received) = input::events();
        let running = match mode {
            Mode::Plan => engine.start_plan_with_skills(request, tools, sink),
            Mode::ReadOnly => engine.with_project_readers().start_with(request, tools, sink),
            _ => engine.start_with(request, tools, sink),
        };
        steering.start(running.clone(), notes)?;
        let (mut session, mut failed, mut said) = (None, false, false);
        // The call whose output is shown as it comes, and whether the last line of it is ended.
        let mut live: Option<(String, bool)> = None;
        // The line of what the model says is ended before anything about the turn.
        let end_line = |said: &mut bool, out: &mut dyn Write| -> std::io::Result<()> {
            if std::mem::take(said) {
                writeln!(out)?;
                out.flush()?;
            }
            Ok(())
        };
        while let Some(event) = steering.next(&received, notes)? {
            if options.stream_json {
                if let Err(e) = json::emit(out, &event, options.thinking, &meter.requests) {
                    running.stop();
                    return Err(e);
                }
                if matches!(event, Event::Text(_) | Event::Thinking(_) | Event::ToolOutput { .. }) {
                    continue;
                }
            }
            match event {
                Event::Started { session: thread, model } => {
                    writeln!(notes, "[{thread} · {model}]")?;
                    session = Some(thread);
                }
                Event::Thinking(piece) => {
                    if options.thinking {
                        write!(notes, "{piece}")?;
                        notes.flush()?;
                    }
                }
                Event::Text(piece) => {
                    // Models like to start with empty lines: a terminal has no use for them.
                    let piece = if said { piece.as_str() } else { piece.trim_start_matches(['\n', '\r']) };
                    if !piece.is_empty() {
                        write!(out, "{piece}")?;
                        out.flush()?;
                        said = true;
                    }
                }
                Event::Steered(id) => steering.applied(&id, notes)?,
                Event::Usage(used) => meter.requests.push(used),
                Event::PlanUpdated(plan) if mode == Mode::Plan => {
                    end_line(&mut said, out)?;
                    if let Some(id) = &session {
                        *proposal = Some((id.clone(), plan));
                        if keyboard.is_some() && options.prompt.is_empty() {
                            writeln!(
                                notes,
                                "{}",
                                tr!(
                                    "Review with /plan. Use /approve-plan to start in default mode.",
                                    "用 /plan 檢視計畫，用 /approve-plan 進入預設模式開始執行。"
                                )
                            )?;
                        } else {
                            writeln!(
                                notes,
                                "{}",
                                trf!(
                                    "Review with --resume {id} --plan and start with --resume {id} --continue.",
                                    "用 --resume {id} --plan 檢視，用 --resume {id} --continue 開始執行。"
                                )
                            )?;
                        }
                    }
                }
                Event::Context { .. } | Event::PlanUpdated(_) | Event::ToolImage { .. } => {}
                Event::NeedsInput(ask) => {
                    end_line(&mut said, out)?;
                    steering.question(&ask, notes)?;
                }
                Event::NeedsApproval(ask) => match rules.decide(&policy, &ask, grants) {
                    Decision::Allow => running.answer(&ask.id, true),
                    Decision::Deny => running.answer(&ask.id, false),
                    Decision::Ask { remember } => {
                        end_line(&mut said, out)?;
                        if let Some(reply) = steering.approve(&ask, remember, notes)? {
                            if reply == input::Grant::Session {
                                grants.remember(&ask);
                            }
                            running.answer(&ask.id, reply != input::Grant::Deny);
                        }
                    }
                },
                Event::Diagnostics { path, text, .. } => writeln!(notes, "[LSP {}]\n{text}", path.display())?,
                Event::ToolOutput { id, text, .. } => {
                    write!(notes, "{text}")?;
                    notes.flush()?;
                    live = Some((id, text.ends_with('\n')));
                }
                Event::ToolTask { task_id, status, message, .. } => {
                    let message = message.unwrap_or_default();
                    writeln!(notes, "    MCP {task_id} · {status} {message}")?;
                }
                Event::ToolProgress { progress, total, message, .. } => {
                    let total = total.map_or_else(String::new, |n| format!("/{n}"));
                    let message = message.unwrap_or_default();
                    writeln!(notes, "    {progress}{total} {message}")?;
                }
                Event::ToolCall { summary, .. } => {
                    meter.tools += 1;
                    end_line(&mut said, out)?;
                    writeln!(notes, "* {summary}")?;
                }
                Event::ToolResult { id, output, failed, warning } => {
                    let shown = live.take().filter(|(call, _)| *call == id);
                    if let Some((_, false)) = shown {
                        writeln!(notes)?;
                    }
                    if let Some(warning) = warning {
                        writeln!(notes, "[{warning}]")?;
                    }
                    if failed {
                        // What a command printed was shown as it came. Only how it ended is new: the last part.
                        let new = if shown.is_some() {
                            output.trim().rsplit("\n\n").next().unwrap_or_default()
                        } else {
                            &output
                        };
                        for line in cut(new.trim(), FAILED_OUTPUT_MAX).lines() {
                            writeln!(notes, "    {line}")?;
                        }
                    }
                }
                Event::Done { note } => {
                    end_line(&mut said, out)?;
                    writeln!(notes, "[{note}]")?;
                    break;
                }
                Event::Failed(why) => {
                    end_line(&mut said, out)?;
                    writeln!(notes, "error: {why}")?;
                    failed = true;
                    break;
                }
            }
        }
        if steering.stopped {
            end_line(&mut said, out)?;
            writeln!(notes, "{}", tr!("[Stopped]", "[已停止]"))?;
            failed = true;
        }
        steering.finish(notes)?;
        if let Some(id) = session.as_deref() {
            meter.finish(id, &options.home(), notes)?;
        }
        Ok(Ended { session, failed, exit: steering.exit, late: steering.late })
    }
}

fn resume_plan(store: &ThreadStore, id: Option<&str>) -> anyhow::Result<String> {
    use anyhow::Context;
    store.plan(id.context("Select a conversation first")?)?.context("No plan yet")?.resume_prompt()
}

fn repo_map(options: &Options, query: &str) -> anyhow::Result<String> {
    use anyhow::Context;
    let dir = options.workspace().context("No project directory")?;
    crate::tools::repository_map(&dir, query, &crate::Cancel::new())
}

fn print_local(result: anyhow::Result<String>, out: &mut dyn Write, notes: &mut dyn Write) -> std::io::Result<i32> {
    match result {
        Ok(text) => {
            writeln!(out, "{}", text.trim_end())?;
            Ok(0)
        }
        Err(error) => {
            writeln!(notes, "error: {error:#}")?;
            Ok(1)
        }
    }
}

/// Do what `command` says with nobody at a keyboard. A turn takes the prompt of the command
/// line or, without one, all that `input` holds. Tools requiring a prompt are declined.
/// What it returns is how the program ends (0: all went well).
pub fn run(
    command: Command,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
    notes: &mut dyn Write,
) -> std::io::Result<i32> {
    run_with(command, Input::Pipe(input), out, notes)
}

/// Do what `command` says at a terminal. The keyboard is read on a thread of its own until
/// the process ends, so that a turn can be asked about, steered and stopped while it runs.
pub fn run_terminal(command: Command, out: &mut dyn Write, notes: &mut dyn Write) -> std::io::Result<i32> {
    if command.options.stream_json {
        return run(command, &mut std::io::empty(), out, notes);
    }
    let keyboard = Keyboard::start(std::io::BufReader::new(std::io::stdin()));
    run_with(command, Input::Keyboard(keyboard), out, notes)
}

/// Where a prompt comes from when the command line gives none.
enum Input<'a> {
    /// Read whole, as the one prompt. Not read when the command line gives the prompt.
    Pipe(&'a mut dyn BufRead),
    Keyboard(Keyboard),
}

/// What a line typed at the prompt of a conversation asks for.
enum Typed {
    /// A local command, and what it says.
    Said(String),
    /// A turn with this prompt, and a skill for it alone.
    Ask(String, Option<String>),
    /// To leave the terminal.
    Exit,
}

/// A conversation at a keyboard: what goes on from one line to the next.
struct Talk<'a> {
    engine: &'a Engine,
    options: &'a Options,
    keyboard: &'a Keyboard,
    /// The thread the next turn goes on with.
    resume: Option<String>,
    session: Session,
}

impl Talk<'_> {
    /// Every command of the prompt is told apart here, and nowhere else.
    fn read(&mut self, line: &str, notes: &mut dyn Write) -> anyhow::Result<Typed> {
        let Self { engine, options, keyboard, resume, session } = self;
        let mode = session.mode;
        let (command, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let args = args.trim();
        Ok(match (Local::parse(command), command) {
            (None, "/exit" | "/quit") if args.is_empty() => Typed::Exit,
            (None, "/mode") => {
                if !args.is_empty() {
                    session.change_mode(Mode::parse(args).map_err(anyhow::Error::msg)?, options)?;
                }
                let name = if options.yes { "--yes" } else { session.mode.name() };
                Typed::Said(trf!("Mode: {name}", "模式：{name}"))
            }
            (None, "/approve-plan") => {
                anyhow::ensure!(mode == Mode::Plan && args.is_empty(), "Use /approve-plan in plan mode");
                let Some((id, plan)) = &session.proposal else { anyhow::bail!("No proposal in the last turn") };
                anyhow::ensure!(
                    Some(id) == resume.as_ref() && engine.threads().plan(id)?.as_ref() == Some(plan),
                    "The plan changed. Request a new proposal."
                );
                let prompt = plan.resume_prompt()?;
                session.change_mode(Mode::Default, options)?;
                writeln!(notes, "{}", tr!("Plan approved. Mode: default", "計畫已核准。模式：default"))?;
                Typed::Ask(prompt, None)
            }
            (None, "/mcp") => {
                // Connecting can ask about a server, and can be stopped like a turn.
                let mut steering = Steering::new(Some(keyboard));
                let op = McpCommand::interactive(args)?;
                anyhow::ensure!(!mode.restricted() || !op.connects(), "MCP connections are disabled in this mode");
                let said = session.mcp.command(op, options, &mut steering, notes);
                if steering.exit { Typed::Exit } else { Typed::Said(said?) }
            }
            (None, "/skills") => {
                anyhow::ensure!(args.is_empty(), "usage: /skills");
                Typed::Said(skills::list(options, notes)?)
            }
            (None, "/skill") => {
                let (name, task) = skills::invocation(args)?;
                Typed::Ask(task.into(), Some(name.into()))
            }
            (None, "/steer") if !args.is_empty() => {
                writeln!(notes, "{}", tr!("Starting a new turn.", "正在開始新回合。"))?;
                Typed::Ask(args.into(), None)
            }
            (None, "/stop" | "/status" | "/steer") => {
                Typed::Said(tr!("No active turn.", "目前沒有執行中的回合。").into())
            }
            (Some(_), _) | (None, "/continue") if !args.is_empty() => anyhow::bail!("unexpected argument"),
            (None, "/continue") if mode.restricted() => {
                anyhow::bail!("Use /approve-plan for a new proposal or leave this mode before continuing")
            }
            (Some(Local::Rollback), _) if mode.restricted() => {
                anyhow::bail!("Rollback is disabled in this mode")
            }
            (Some(local), _) => Typed::Said(local.run(engine, resume.as_deref(), options, notes)?),
            (None, "/continue") => Typed::Ask(resume_plan(engine.threads(), resume.as_deref())?, None),
            (None, "/repo-map") => Typed::Said(repo_map(options, args)?),
            (None, "/usage" | "/cost" | "/context") => {
                Typed::Said(usage::interactive(&options.home(), resume.as_deref(), command, args)?)
            }
            _ => match sessions::interactive(engine.threads(), resume, line)? {
                Some(message) => Typed::Said(message),
                None => Typed::Ask(line.into(), None),
            },
        })
    }
}

fn run_with(command: Command, input: Input<'_>, out: &mut dyn Write, notes: &mut dyn Write) -> std::io::Result<i32> {
    let Command { mut options, what } = command;
    if let Some(lang) = options.lang {
        crate::set_lang(lang);
    }
    let engine = engine(&options);
    match what {
        What::Help => {
            write!(out, "{USAGE}")?;
            Ok(0)
        }
        What::Version => {
            writeln!(out, "wnk-harness {}", env!("CARGO_PKG_VERSION"))?;
            Ok(0)
        }
        What::RepoMap(query) => print_local(repo_map(&options, &query), out, notes),
        What::Skills => print_local(skills::list(&options, notes), out, notes),
        What::Mcp(operation) => {
            let keyboard = match &input {
                Input::Keyboard(keyboard) => Some(keyboard),
                Input::Pipe(_) => None,
            };
            let mut controls = Steering::new(keyboard);
            let result = mcp::Session::default().command(operation, &options, &mut controls, notes);
            print_local(result, out, notes)
        }
        What::Usage(scope) => {
            print_local(usage::report(&options.home(), options.resume.as_deref(), &scope), out, notes)
        }
        What::Local(action) => print_local(action.run(&engine, options.resume.as_deref(), &options, notes), out, notes),
        What::Tree => print_local(sessions::tree(engine.threads(), options.resume.as_deref()), out, notes),
        What::Fork(turn) => print_local(sessions::fork(engine.threads(), options.resume.as_deref(), turn), out, notes),
        What::Check => match engine.check_model(options.model.as_deref()) {
            Ok(status) => {
                writeln!(out, "{status}")?;
                Ok(0)
            }
            Err(why) => {
                writeln!(notes, "error: {why}")?;
                Ok(1)
            }
        },
        What::ListModels => {
            let book = match engine.models_store().load() {
                Ok(book) => book,
                Err(problem) => {
                    writeln!(notes, "error: {problem}")?;
                    return Ok(1);
                }
            };
            for choice in book.choices() {
                writeln!(out, "{}\t{}\t{}k", choice.key, choice.label, choice.context_window / 1024)?;
            }
            Ok(0)
        }
        What::Init => match engine.models_store().ensure_file() {
            Ok(file) => {
                writeln!(out, "{}", file.display())?;
                Ok(0)
            }
            Err(error) => {
                writeln!(notes, "error: {error:#}")?;
                Ok(1)
            }
        },
        What::Run | What::Continue => {
            if what == What::Continue {
                match resume_plan(engine.threads(), options.resume.as_deref()) {
                    Ok(prompt) => options.prompt = prompt,
                    Err(error) => {
                        writeln!(notes, "error: {error:#}")?;
                        return Ok(1);
                    }
                }
            }
            let unready = match engine.models_store().load() {
                Err(problem) => Some(problem),
                Ok(book) if !book.has_models() => {
                    let file = engine.models_store().path().display();
                    Some(format!("no models in {file} yet (wnk-harness --init writes one to fill in)"))
                }
                Ok(_) => None,
            };
            if let Some(problem) = unready {
                writeln!(notes, "error: {problem}")?;
                return Ok(1);
            }
            let engine = if let Some(path) = &options.lsp {
                match crate::lsp::Servers::load(path) {
                    Ok(servers) => engine.with_lsp(servers),
                    Err(e) => {
                        writeln!(notes, "error: {}: {e:#}", path.display())?;
                        return Ok(1);
                    }
                }
            } else {
                engine
            };
            let engine = if let Some(path) = &options.hooks {
                match hooks::Commands::load(path) {
                    Ok(commands) => engine.with_hook(commands),
                    Err(error) => {
                        writeln!(notes, "error: {error:#}")?;
                        return Ok(1);
                    }
                }
            } else {
                engine
            };
            let workspace = options.workspace();
            let mut session = Session::new(options.mode);
            if let Some(path) = &options.permissions {
                session.rules = match permissions::Rules::load(path) {
                    Ok(rules) => rules,
                    Err(error) => {
                        writeln!(notes, "error: {}: {error:#}", path.display())?;
                        return Ok(1);
                    }
                }
            }
            let turn = |prompt: String, resume: Option<String>, skill| Turn {
                engine: &engine,
                options: &options,
                skill,
                request: Request {
                    prompt,
                    project_rules: workspace.is_some(),
                    model: options.model.clone(),
                    workspace: workspace.clone(),
                    resume,
                    ..Request::default()
                },
            };
            let keyboard = match input {
                // One turn, and nobody to answer it.
                Input::Pipe(reader) => {
                    let mut prompt = options.prompt.clone();
                    if prompt.is_empty() {
                        reader.read_to_string(&mut prompt)?;
                    }
                    if prompt.trim().is_empty() {
                        writeln!(notes, "error: nothing to ask")?;
                        return Ok(1);
                    }
                    let ended = turn(prompt, options.resume.clone(), None).run(&mut session, None, out, notes)?;
                    return Ok(i32::from(ended.failed));
                }
                Input::Keyboard(keyboard) => keyboard,
            };
            if !options.prompt.is_empty() {
                let ended = turn(options.prompt.clone(), options.resume.clone(), None).run(
                    &mut session,
                    Some(&keyboard),
                    out,
                    notes,
                )?;
                return Ok(i32::from(ended.failed));
            }
            // A conversation: a turn a line, until the input ends.
            let mut talk = Talk {
                engine: &engine,
                options: &options,
                keyboard: &keyboard,
                resume: options.resume.clone(),
                session,
            };
            let mut late: Option<String> = None;
            loop {
                let (prompt, skill) = if let Some(instruction) = late.take() {
                    // Kept as it was typed: an instruction is never read as a command of the prompt.
                    writeln!(notes, "{}", tr!("Starting a new turn.", "正在開始新回合。"))?;
                    (instruction, None)
                } else {
                    write!(notes, "> ")?;
                    notes.flush()?;
                    let Some(line) = keyboard.prompt()? else {
                        writeln!(notes)?;
                        return Ok(0);
                    };
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    match talk.read(line, notes) {
                        Ok(Typed::Ask(prompt, skill)) => (prompt, skill),
                        Ok(Typed::Said(message)) => {
                            writeln!(notes, "{}", message.trim_end())?;
                            continue;
                        }
                        Ok(Typed::Exit) => return Ok(0),
                        Err(error) => {
                            writeln!(notes, "error: {error:#}")?;
                            continue;
                        }
                    }
                };
                let ended =
                    turn(prompt, talk.resume.clone(), skill).run(&mut talk.session, Some(&keyboard), out, notes)?;
                if ended.exit {
                    return Ok(0);
                }
                late = ended.late;
                // A turn that failed before its thread was there goes on with the one before.
                talk.resume = ended.session.or(talk.resume.take());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::turn::engine::tests::ScriptedTransport;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn a_command_line_is_read() {
        assert_eq!(parse(args("--help")).map(|command| command.what), Ok(What::Help));
        assert_eq!(parse(args("-V")).map(|command| command.what), Ok(What::Version));
        let Ok(Command { options, what: What::Run }) =
            parse(args("-m vllm/qwen -C work --yes --lang zh-TW fix the test"))
        else {
            panic!("not a run")
        };
        assert_eq!(options.model.as_deref(), Some("vllm/qwen"));
        assert_eq!((options.cwd, options.yes, options.lang), (Some("work".into()), true, Some(Lang::ZhTw)));
        assert_eq!(options.prompt, "fix the test");

        let Ok(Command { options, what: What::Check }) = parse(args("--models here/models.toml --threads t --check"))
        else {
            panic!("not a check")
        };
        assert_eq!((options.models, options.threads), (Some("here/models.toml".into()), Some("t".into())));
        assert!(
            matches!(parse(args("--list-models --home h")), Ok(Command { options: o, what: What::ListModels }) if o.home == Some("h".into()))
        );
        assert!(matches!(parse(args("--init")), Ok(Command { what: What::Init, .. })));
        // After `--`, what looks like an option is part of the prompt.
        assert!(
            matches!(parse(args("-y -- --help me")), Ok(Command { options: o, what: What::Run }) if o.prompt == "--help me" && o.yes)
        );

        assert_eq!(parse(args("--model")), Err("--model needs a value".into()));
        assert_eq!(parse(args("--nope")), Err("unknown option --nope".into()));
        assert_eq!(parse(args("--lang fr")), Err("--lang is en or zh-TW, not fr".into()));
    }

    #[test]
    fn repo_map_reads_the_selected_folder_offline() {
        let dir = crate::test_temp::path("cli-map");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("main.rs"), "fn main() {}\npub struct ResultRow;").unwrap();
        let command = parse(["--repo-map", "resultrow", "-C", dir.to_str().unwrap()].map(String::from)).unwrap();
        let (mut output, mut notes) = (Vec::new(), Vec::new());
        let code = run(command, &mut &b""[..], &mut output, &mut notes).unwrap();
        assert_eq!(code, 0);
        assert!(notes.is_empty());
        assert_eq!(String::from_utf8(output).unwrap(), "main.rs\n  2: struct ResultRow\n");
    }

    #[test]
    fn it_says_where_its_files_are_and_what_is_wrong_with_them() {
        let dir = crate::test_temp::path("agent-cli");
        let home = dir.to_string_lossy().into_owned();
        let run_it = |line: Vec<String>, typed: &str| {
            let (mut out, mut notes) = (Vec::new(), Vec::new());
            let code = run(parse(line).unwrap(), &mut typed.as_bytes(), &mut out, &mut notes).unwrap();
            (code, String::from_utf8(out).unwrap(), String::from_utf8(notes).unwrap())
        };
        let with_home = |rest: &str| {
            let mut line = vec!["--home".to_string(), home.clone()];
            line.extend(args(rest));
            line
        };

        // Nothing there: a turn says how to start, and --init writes the file.
        let (code, _, notes) = run_it(with_home("hello"), "");
        assert!(code == 1 && notes.contains("--init"), "{notes}");
        let (code, out, _) = run_it(with_home("--init"), "");
        assert!(code == 0 && out.trim().ends_with("models.toml") && dir.join("models.toml").is_file(), "{out}");
        // What --init wrote lists no model yet.
        let (code, out, _) = run_it(with_home("--list-models"), "");
        assert_eq!((code, out.as_str()), (0, ""));

        // --models reads another file than the one of --home.
        let other = dir.join("other.toml");
        std::fs::write(
            &other,
            "[providers.vllm]\nbase_url = \"http://127.0.0.1:9/v1\"\n\n[[providers.vllm.models]]\nid = \"qwen\"\nname = \"Qwen\"\ncontext_window = 16384\n",
        )
        .unwrap();
        let mut line = with_home("--list-models --models");
        line.push(other.to_string_lossy().into_owned());
        let (code, out, _) = run_it(line, "");
        assert_eq!((code, out.as_str()), (0, "vllm/qwen\tQwen\t16k\n"));

        // A file that makes no sense is said, not passed over.
        std::fs::write(dir.join("models.toml"), "[providers.vllm]\nbase_url = \"\"\n").unwrap();
        let (code, _, notes) = run_it(with_home("--list-models"), "");
        assert!(code == 1 && notes.starts_with("error: "), "{notes}");

        let (code, out, _) = run_it(args("--version"), "");
        assert!(code == 0 && out.starts_with("wnk-harness "), "{out}");
    }

    #[test]
    fn in_a_terminal_it_asks_before_a_tool_and_keeps_what_is_said_apart_from_the_rest() {
        let dir = crate::test_temp::path("agent-terminal");
        std::fs::create_dir_all(dir.join("work")).unwrap();
        let call = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"I will write it.\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"write\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\",\\\"content\\\":\\\"x\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let answer = "data: {\"choices\":[{\"delta\":{\"content\":\"Done.\"}}]}\n\ndata: [DONE]\n\n";
        let scripted = |streams: Vec<&str>| {
            let transport = Arc::new(ScriptedTransport::new(streams.into_iter().map(String::from).collect()));
            std::fs::write(
                dir.join("models.toml"),
                "[providers.vllm]\nbase_url = \"http://127.0.0.1:8000/v1\"\n\n[[providers.vllm.models]]\nid = \"qwen\"\n",
            )
            .unwrap();
            Engine::in_folder(&dir).with_transport(transport)
        };
        let ask = |engine: &Engine, keyboard: Option<&Keyboard>, yes: bool| {
            let options = Options { home: Some(dir.clone()), yes, ..Options::default() };
            let request = Request { prompt: "write".into(), workspace: Some(dir.join("work")), ..Request::default() };
            let (mut out, mut notes) = (Vec::new(), Vec::new());
            let turn = Turn { engine, options: &options, request, skill: None };
            let ended = turn.run(&mut Session::default(), keyboard, &mut out, &mut notes).unwrap();
            (ended, String::from_utf8(out).unwrap(), String::from_utf8(notes).unwrap())
        };

        // Someone says yes: the file is written, and only what the model said is on the output.
        let engine = scripted(vec![call, answer]);
        let (ended, out, notes) = ask(&engine, Some(&Keyboard::replying("y")), false);
        assert!(!ended.failed && ended.session.is_some());
        assert_eq!(out, "I will write it.\nDone.\n");
        assert!(
            notes.contains("? Write a.txt") && notes.contains("allow? [y/N]") && notes.contains("* Write a.txt"),
            "{notes}"
        );
        assert!(dir.join("work").join("a.txt").is_file());
        std::fs::remove_file(dir.join("work").join("a.txt")).unwrap();

        // Anything but a yes is a no, and so is nobody being there.
        let (_, _, notes) = ask(&scripted(vec![call, answer]), Some(&Keyboard::replying("")), false);
        assert!(notes.contains("Permission denied") && !dir.join("work").join("a.txt").exists(), "{notes}");
        let (_, _, notes) = ask(&scripted(vec![call, answer]), None, false);
        assert!(notes.contains("pass --yes") && !dir.join("work").join("a.txt").exists(), "{notes}");
        // --yes asks nobody.
        let (_, _, notes) = ask(&scripted(vec![call, answer]), None, true);
        assert!(!notes.contains("allow?") && dir.join("work").join("a.txt").is_file(), "{notes}");
    }

    #[test]
    fn a_proposal_survives_the_turn_and_only_explicit_review_starts_execution() {
        use crate::turn::engine::tests::{answer, scripted, tool};
        use serde_json::json;
        let propose = |status| tool("update_plan", json!({"steps":[{"step":"Change a","status":status}]}));
        let write = || tool("write", json!({"path":"a","content":"changed"}));
        let done = || answer(json!({"content":"done"}), "stop");
        let (engine, transport, mut request) =
            scripted(vec![propose("completed"), write(), propose("pending"), done(), write(), done()]);
        request.project_rules = true;
        let work = request.workspace.clone().unwrap();
        let mode = parse(args("--mode plan")).unwrap().options.mode;
        let options = Options { mode, home: Some(work.join(".home")), ..Default::default() };
        let keyboard = Keyboard::start(&b""[..]);
        let mut talk =
            Talk { engine: &engine, options: &options, keyboard: &keyboard, resume: None, session: Session::new(mode) };
        let mut notes = Vec::new();
        assert!(talk.read("/approve-plan", &mut notes).is_err());
        let turn = Turn { engine: &engine, options: &options, request: request.clone(), skill: None };
        let end = turn.run(&mut talk.session, Some(&keyboard), &mut Vec::new(), &mut notes).unwrap();
        assert!(!end.failed && !work.join("a").exists(), "{}", String::from_utf8_lossy(&notes));
        talk.resume = end.session;
        let Typed::Said(plan) = talk.read("/plan", &mut notes).unwrap() else { panic!() };
        assert!(plan.contains("[ ] Change a"));
        for action in ["/continue", "/rollback", "/mcp tools", "/approve-plan extra"] {
            assert!(talk.read(action, &mut notes).is_err());
        }
        let Typed::Ask(prompt, _) = talk.read("/approve-plan", &mut notes).unwrap() else { panic!() };
        assert!(prompt.contains("Next step: Change a"));
        assert_eq!(talk.session.mode, Mode::Default);
        assert!(talk.read("/approve-plan", &mut notes).is_err());
        request.resume = talk.resume.clone();
        request.prompt = prompt;
        let turn = Turn { engine: &engine, options: &options, request, skill: None };
        let end = turn.run(&mut talk.session, Some(&Keyboard::replying("y")), &mut Vec::new(), &mut notes).unwrap();
        assert!(!end.failed);
        assert_eq!(std::fs::read_to_string(work.join("a")).unwrap(), "changed");
        let sent = transport.requests.lock().unwrap();
        assert!(sent[0]["messages"][0]["content"].as_str().unwrap().contains("Plan mode"));
        let names: Vec<_> =
            sent[0]["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap()).collect();
        assert!(
            names.contains(&"update_plan")
                && names.contains(&"ask_user")
                && !names.contains(&"write")
                && !names.contains(&"shell")
        );
        assert!(sent[1]["messages"].to_string().contains("only accepts pending"));
        assert!(sent[4]["tools"].to_string().contains("shell"));
        assert!(matches!(talk.read("/mode plan", &mut notes), Ok(Typed::Said(_))));
        assert!(talk.read("/approve-plan", &mut notes).is_err());
    }

    #[test]
    fn what_a_failed_command_printed_is_shown_once() {
        use crate::turn::engine::tests::{answer, scripted, tool};
        use serde_json::json;
        let (engine, _, request) = scripted(vec![
            tool("shell", json!({"command":"echo only-once; exit 3"})),
            answer(json!({"content":"done"}), "stop"),
        ]);
        let options = Options { yes: true, home: request.workspace.clone(), ..Default::default() };
        let mut notes = Vec::new();
        let turn = Turn { engine: &engine, options: &options, request, skill: None };
        turn.run(&mut Session::default(), None, &mut Vec::new(), &mut notes).unwrap();
        let notes = String::from_utf8(notes).unwrap();
        // In the line that names the call, and as the command printed it: not again with its result.
        assert_eq!(notes.matches("only-once").count(), 2, "{notes}");
        assert!(notes.contains("    [exit code 3"), "{notes}");
    }

    #[test]
    fn a_line_at_the_prompt_is_one_command_or_one_prompt() {
        let dir = crate::test_temp::path("agent-prompt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("models.toml"),
            "[providers.vllm]\nbase_url = \"http://127.0.0.1:8000/v1\"\n\n[[providers.vllm.models]]\nid = \"qwen\"\n",
        )
        .unwrap();
        let command = parse(["--home", dir.to_str().unwrap()].map(String::from)).unwrap();
        // None of these starts a turn, so no server is asked.
        let typed = Keyboard::start(
            &b"/status\n\n/skills all\n/skill review\n/plan\n/usage all\n/mcp\n/mcp bogus\n/exit\nnot read\n"[..],
        );
        let (mut out, mut notes) = (Vec::new(), Vec::new());
        assert_eq!(run_with(command, Input::Keyboard(typed), &mut out, &mut notes).unwrap(), 0);
        assert!(out.is_empty());
        assert_eq!(
            String::from_utf8(notes).unwrap(),
            "> No active turn.\n> > error: usage: /skills\n> error: /skill <name> <task>\n\
             > error: Select a conversation with --resume <id>\n> No usage recorded.\n\
             > No MCP servers. Run --mcp-init to create mcp/mcp.toml.\n\
             > error: /mcp [list | reload | login <name> [client-id] | logout <name> | tools [name] | test <name> | enable <name> | disable <name>]\n> "
        );
    }
}
