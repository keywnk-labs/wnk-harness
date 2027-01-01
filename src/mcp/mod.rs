//! Optional tools from explicitly configured MCP servers. Hosts choose the configuration and approve launches.

mod config;

pub use config::{Config, Server};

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
}
