//! Connect approved MCP servers and register their tools for a single turn.
//!
//! The CLI reads settings from its home. Library hosts explicitly select every server and supply a
//! launch policy. [Connection::into_tools] preserves the engine's normal approval flow.
//! Discovery and calls block the caller. The transport runs on a worker with its own Tokio runtime.
//!
//! ```no_run
//! use std::path::Path;
//! use wnk_harness::{Cancel, Engine, Request, Sink, TurnHandle};
//! use wnk_harness::mcp::{Config, Error, Launch};
//!
//! fn run(engine: &Engine, request: Request, events: Sink, settings: &Path,
//!        folder: &Path, cancel: &Cancel, mut allow: impl FnMut(&Launch<'_>) -> bool)
//!        -> Result<TurnHandle, Error> {
//!     let config = Config::load(settings)?;
//!     let mut taken = engine.tool_names().map(str::to_owned).collect();
//!     let mut tools = Vec::new();
//!     for (name, server) in config.servers() {
//!         if server.enabled() {
//!             let plan = config.authorize(name, folder, &|key| std::env::var(key).ok(), &mut allow)?;
//!             tools.extend(plan.connect(cancel)?.into_tools(&mut taken));
//!         }
//!     }
//!     Ok(engine.start_with(request, tools, events))
//! }
//! ```
//!
//! Answer [crate::Event::NeedsApproval] through [crate::TurnHandle::answer]. A launch grant
//! allows a local server to start. It grants no permission to invoke a tool.

mod client;
mod config;
mod http;
mod stdio;
#[cfg(test)]
pub(crate) mod tests;
mod tools;
mod trust;

const MESSAGE_BYTES: usize = 8 * 1024 * 1024;
pub use client::{Connection, Tool};

pub use config::{Config, Server};
pub use trust::{Authorized, Launch, Trust};

/// Safe, bounded diagnostics. Raw server responses and parser messages can contain credentials.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("could not read MCP settings")]
    Read,
    #[error("invalid MCP {0}")]
    Format(&'static str),
    #[error("invalid transport or timeouts for MCP server {0}")]
    Invalid(String),
    #[error("MCP size limit exceeded")]
    Limit,
    #[error("MCP server is not configured")]
    Unknown,
    #[error("missing or invalid environment reference in MCP settings")]
    Environment,
    #[error("MCP program or working directory was not found")]
    Program,
    #[error("MCP launch was not approved")]
    Denied,
    #[error("cannot save MCP launch approval")]
    Trust,
    #[error("invalid or reserved MCP header")]
    Header,
    #[error("could not start MCP transport")]
    Start,
    #[error("MCP connection failed during protocol negotiation. Check the server and credentials.")]
    Handshake,
    #[error("MCP server requires authorization. Check credentials and permissions.")]
    Auth,
    #[error("no compatible MCP protocol version")]
    Version,
    #[error("MCP server did not return a valid tool list")]
    List,
    #[error("MCP tool call failed. Its effects are unknown. Do not retry automatically.")]
    Call,
    #[error("MCP operation timed out")]
    Timeout,
    #[error("MCP operation cancelled")]
    Stopped,
    #[error("unknown or disallowed MCP tool")]
    Forbidden,
}
