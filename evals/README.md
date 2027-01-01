# Evaluate Wnk Harness

Run from the repository root.

```powershell
.\scripts\eval.ps1 -List
.\scripts\eval.ps1
.\scripts\eval.ps1 -Case file-edit -Repeat 3
.\scripts\eval.ps1 -Live -Model local/qwen
```

The script prints a report path under `.wnk-harness-dev/evals/`. The default
replay follows the calls in [cases.json](cases.json) using an in-memory
transport. A replay score checks the engine, tool availability, permissions
and task verification. It measures no model quality. The two MCP cases launch
only the bundled echo fixture over stdio. `mcp` offers echo directly.
`mcp-search` requires local discovery before the call and checks both outputs.

Use `-Live` to send each selected task and its tool results to a configured
model. This can incur charges. The default is `.wnk-harness-dev/models.toml`.
Use `-Models PATH` for a different file. Export any referenced environment
variables before running. The evaluation script does not load a saved key.
Omit `-Model` for the configured default. Keep the same cases and model
settings when comparing versions.

Equivalent Cargo commands work on other platforms. The executable writes
JSON to standard output or a new file selected with `--out`. Supplying
`--models` selects live mode.

```sh
cargo run --locked --example eval -- --list
cargo run --locked --example eval -- --case recovery --repeat 2
cargo run --locked --example eval -- --models ./models.toml --model local/qwen --out results.json
cargo test --locked --example eval
```

Each run starts in a new temporary project with a private transcript. It
exposes only file tools and the fixture's echo tool where needed. The host
denies operations outside the project. No shell, user hooks, MCP
configuration or skills are loaded. A time limit of 180 seconds and a
request count guard stop runaway cases. Use small, trusted fixture data.

## Read a report

A case passes when the turn finishes, no operation was denied, all required
tools succeed in order, the requested evidence appears in successful tool
results and the final answer, and all final file contents match. An unexpected
file, missing file or wrong content counts as an incorrect edit. The recovery
case also requires a successful tool after a failure. This is deterministic
scoring for these specific tasks. It does not grade prose or run generated code.
A failed case gives exit code 1. Reasons are listed per case.

`success_rate` ranges from 0 to 1 over all repetitions. Per-case results
include elapsed milliseconds, tool names and counts, failures, recovery,
denials, incorrect edits, completed model requests, input and output tokens
and estimated USD cost. Missing provider counts or pricing yield null.
Reports omit prompts, responses, tool arguments and file contents.

To add a case, give it a name, prompt, flat text files and a required
sequence of successful tools in `needs`. A tool named `demo__…` there starts
the echo fixture for the case, and `search_tools` has the case find it first. Set `expected` to new or changed
file contents, `contains` to required answer fragments and `evidence` to
required tool output fragments. The `calls` and `answer` fields drive
offline replay only. Cargo rebuilds the example when the suite changes.
