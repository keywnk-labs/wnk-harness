# Wnk Harness development guide

Read [README.md](README.md) for the CLI, model configuration and library usage.
This repository builds one Rust package with the `wnk_harness` library and the `wnk-harness` CLI.

## Where to work

- [src/lib.rs](src/lib.rs) defines the requests, events, actions and approvals a host sees.
- [src/turn/engine.rs](src/turn/engine.rs) constructs an engine and starts a turn.
  [The runner](src/turn/runner.rs) handles tool calls, approvals, steering and cancellation.
  The other modules in `src/turn/` handle project guidance, subagents, hooks, plans and progress.
- [src/turn/threads.rs](src/turn/threads.rs) stores a JSONL transcript per thread.
  Its submodules handle branches, checkpoints, summaries, writer locks and tool output paging.
- [src/llm/models.rs](src/llm/models.rs) reads `models.toml`.
  [The client](src/llm/client.rs) parses responses from OpenAI-compatible servers.
- [src/tools/tool.rs](src/tools/tool.rs) defines `AgentTool` for built-in and host-provided tools.
  [ShellRunner](src/tools/shell.rs) lets a host choose how to run commands.
- [src/cli.rs](src/cli.rs) and [src/main.rs](src/main.rs) implement the terminal client.
  [Input](src/cli/input.rs) owns terminal lines and matches approval replies to visible requests.
  [Usage](src/usage.rs) measures completed model requests. The [CLI ledger](src/cli/usage.rs) stores counts and prices only.
- [Skills](src/skills.rs) reads trusted skill directories. The [CLI](src/cli/skills.rs) selects the roots.
- [MCP](src/mcp/mod.rs) connects to approved servers and adapts each tool to `AgentTool`.
  [CLI sessions](src/cli/mcp.rs) own launch consent, file selection and per-session overrides.
  [src/lang.rs](src/lang.rs) supplies English and Traditional Chinese messages.

## Host and tool boundaries

- Keep the library independent of its hosts. Accept paths through `Engine::new`, the language
  through `set_lang`, a shell through `Engine::with_shell` and tools for a turn through `Engine::start_with`.
  Read `models.toml` at the start of each turn.
- Report library activity through `Event`. Only the CLI writes to the terminal.
  Send model text to standard output and diagnostics and approval prompts to standard error.
- CLI permission modes apply to the resolved actions. Keep plan turns limited to readers and
  pending steps. Keep user questions separate from tool authorization. Either wait must yield
  to steering and cancellation. Enable questions only for a host that handles `Event::NeedsInput`.
- Describe each tool call with `AgentTool::describe` before execution. Wait for the host to
  answer `Event::NeedsApproval`. Identify external tools with `Action::Tool` and their source.
  Only a tool that changes nothing outside the conversation runs without it (`AgentTool::needs_approval`).
  Cancellation must also interrupt approval waits.
- Only load CLI hook commands from an explicit `--hooks` file. Keep subagents one level deep.
  Share the parent approval channel, cancellation and checkpoints.
- Ask the user before a server from a project's file starts or is reached, separately from tool approval.
  The home settings need no question. Never invoke a tool in a connection test.
  Keep credentials out of output. Keep a server for the session while its plan is the same (`Connection::serves`),
  and end each one when the session ends.
  Use local MCP fixtures for tests. Never replay an external tool call after a transport failure.
  Index only filtered MCP tools. Apply search results between model requests, keeping the system
  prompt stable. Each selected tool keeps its original approval and execution path.
- Keep the full transcript for history and forks. Repair interrupted exchanges with `threads::mend`.
  Store summaries separately. Fold tool results only in messages prepared for the model.
- Preserve the cached prefix during each turn. Add newly discovered folder guidance as an engine
  notice. Change the system message only at the start of a turn.
  Send host context that differs between turns with the prompt (`Request::prompt_context`).

## Local checks

Use `test_temp` for isolated files and a scripted `Transport` for model responses.
Keep tests independent of user settings, credentials and live model servers.

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo doc --no-deps --locked
```
