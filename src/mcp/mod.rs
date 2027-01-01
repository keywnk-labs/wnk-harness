//! Optional tools from explicitly configured MCP servers. Hosts choose the configuration and approve launches.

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
