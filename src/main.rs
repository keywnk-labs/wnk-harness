//! The `wnk-harness` command (see [`wnk_harness::cli`]).

use std::io::IsTerminal;
use std::process::ExitCode;

use wnk_harness::cli;

fn main() -> ExitCode {
    let command = match cli::parse(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(problem) => {
            eprintln!("wnk-harness: {problem}\nTry `wnk-harness --help`.");
            return ExitCode::from(2);
        }
    };
    let stdin = std::io::stdin();
    let terminal = stdin.is_terminal();
    let (mut out, mut notes) = (std::io::stdout(), std::io::stderr());
    let result = if terminal
        && matches!(
            command.what,
            cli::What::Run | cli::What::Continue | cli::What::Mcp(cli::McpCommand::Test(_) | cli::McpCommand::Tools(_))
        ) {
        cli::run_terminal(command, &mut out, &mut notes)
    } else {
        cli::run(command, &mut stdin.lock(), &mut out, &mut notes)
    };
    match result {
        Ok(0) => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        // Nobody reads what it prints any more: not an error to tell about.
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("wnk-harness: {error}");
            ExitCode::FAILURE
        }
    }
}
