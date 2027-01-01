//! Optional tools from explicitly configured MCP servers. Hosts choose the configuration and approve launches.

mod config;
mod trust;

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
}
