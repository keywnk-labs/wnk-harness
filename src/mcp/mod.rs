//! Connect approved MCP servers and register their tools for a single turn.
//!
//! The CLI reads settings from its home. Library hosts explicitly select every server and supply a
//! launch policy. [Connection::agent_tools] preserves the engine's normal approval flow.
//! Discovery and calls block the caller. One worker thread with its own Tokio runtime serves
//! every connection, so several servers connect together ([connect], or [prepare] with the
//! connections of the turn before).
//!
//! ```no_run
//! use std::path::Path;
//! use std::sync::Arc;
//! use wnk_harness::{Cancel, Engine, Request, Sink, TurnHandle};
//! use wnk_harness::mcp::{Config, Error, Launch};
//!
//! // `allow` is the rule of the host: what it asks the user about, and what it remembers.
//!
//! fn run(engine: &Engine, request: Request, events: Sink, settings: &Path,
//!        folder: &Path, cancel: &Cancel, mut allow: impl FnMut(&Launch<'_>) -> bool)
//!        -> Result<TurnHandle, Error> {
//!     let config = Config::load(settings)?;
//!     let mut taken = engine.tool_names().map(str::to_owned).collect();
//!     let mut tools = Vec::new();
//!     for (name, server) in config.servers() {
//!         if server.enabled() {
//!             let pending = config.resolve(name, folder, &|key| std::env::var(key).ok())?;
//!             if !allow(&pending.launch()) {
//!                 return Err(Error::Denied);
//!             }
//!             // Kept for the next turn as well, a connection goes on: see Connection::serves.
//!             let connection = Arc::new(pending.allow().connect(cancel)?);
//!             tools.extend(connection.agent_tools(&mut taken));
//!         }
//!     }
//!     Ok(engine.start_with(request, tools, events))
//! }
//! ```
//!
//! Answer [crate::Event::NeedsApproval] through [crate::TurnHandle::answer]. Allowing a server
//! lets it start or be reached. It grants no permission to invoke a tool.

mod client;
mod config;
mod handler;
mod http;
pub mod oauth;
mod operations;
mod search;
pub(crate) use search::Search;
pub use search::ToolSearch;
mod skills;
mod stdio;
mod tasks;
#[cfg(test)]
pub(crate) mod tests;
mod tools;
mod trust;

const MESSAGE_BYTES: usize = 8 * 1024 * 1024;
pub use client::{Connection, Tool, close, connect, prepare};
pub(crate) use client::{stopped, worker};

pub use config::{Config, Server};
pub use trust::{Authorized, Launch, Pending, Target, Trust};

/// Why something failed, with its cause in words that are safe to show. What a server, the SDK
/// or the system said is cut short and holds no value of a referenced variable.
/// What a parser quotes from the settings is left out.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("cannot read MCP settings: {0}")]
    Read(std::io::Error),
    #[error("invalid {what}: {reason}")]
    Format { what: &'static str, reason: String },
    /// The settings of the server that was asked for cannot be used.
    #[error("invalid settings: {0}")]
    Invalid(String),
    #[error("MCP size limit exceeded")]
    Limit,
    #[error("MCP server is not configured")]
    Unknown,
    #[error("{0}")]
    Environment(String),
    #[error("{0}")]
    Program(String),
    #[error("MCP launch was not approved")]
    Denied,
    #[error("cannot save MCP launch approval: {0}")]
    Trust(std::io::Error),
    #[error("MCP header {0} is reserved or not valid")]
    Header(String),
    #[error("could not start MCP transport: {0}")]
    Start(String),
    #[error("MCP connection failed: {0}")]
    Handshake(String),
    #[error("MCP server requires authorization. Check credentials and permissions.")]
    Auth,
    #[error("MCP OAuth failed during {step}: {reason}")]
    OAuth { step: &'static str, reason: String },
    #[error("MCP server does not speak protocol version 2026-07-28")]
    Version,
    #[error("MCP server did not return a valid tool list: {0}")]
    List(String),
    /// Nothing was sent: the connection ended before this call.
    #[error("MCP connection is closed")]
    Closed,
    #[error("MCP tool call failed: {0}. Its effects are unknown. Do not retry automatically.")]
    Call(String),
    #[error("MCP operation timed out")]
    Timeout,
    #[error("MCP operation cancelled")]
    Stopped,
    #[error("unknown or disallowed MCP tool")]
    Forbidden,
}

/// Characters kept of what something else said went wrong.
const REASON_MAX: usize = 300;

/// What `said` says, short enough to show and without the credentials of this connection.
fn reason(said: impl std::fmt::Display, secrets: &trust::Secrets) -> String {
    crate::util::cut(&secrets.clean(&said.to_string()), REASON_MAX)
}

/// A parser puts what it found in the settings between double quotes, and that can be a
/// credential written there. The names it gives are in backticks and stay.
fn unquoted(message: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    let mut chars = message.chars();
    while let Some(c) = chars.next() {
        match (quoted, c) {
            (_, '"') => {
                quoted = !quoted;
                out.push_str(if quoted { "\"…" } else { "\"" });
            }
            (true, '\\') => drop(chars.next()),
            (true, _) => {}
            (false, _) => out.push(c),
        }
    }
    crate::util::cut(&out, REASON_MAX)
}
