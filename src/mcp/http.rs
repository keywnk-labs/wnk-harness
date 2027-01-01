//! Send credentials only to the configured endpoint. A tool may already have run when the response fails.

use super::{Error, trust::Variables};
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::transport::streamable_http_client::{StreamableHttpClientTransport, StreamableHttpClientTransportConfig};

pub(super) fn transport(
    url: &str,
    headers: &Variables,
) -> Result<StreamableHttpClientTransport<reqwest::Client>, Error> {
    // Use the embedding application's provider if it already selected one.
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::ring::default_provider().install_default();
    }
    // One client for every address: its settings are the same, and each server has its own headers.
    static CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> = std::sync::OnceLock::new();
    let client = CLIENT
        .get_or_init(|| {
            let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
            builder.retry(reqwest::retry::never()).build().map_err(|error| error.to_string())
        })
        .clone()
        .map_err(Error::Start)?;
    let mut custom = std::collections::HashMap::new();
    for (key, text) in headers {
        let refused = || Error::Header(crate::util::cut(key, 64));
        let name = HeaderName::from_bytes(key.as_bytes()).map_err(|_| refused())?;
        if name.as_str().starts_with("mcp-")
            || matches!(
                name.as_str(),
                "host" | "connection" | "content-length" | "transfer-encoding" | "content-type" | "accept"
            )
        {
            return Err(refused());
        }
        let mut value = HeaderValue::from_str(text).map_err(|_| refused())?;
        value.set_sensitive(true);
        if custom.insert(name, value).is_some() {
            return Err(refused());
        }
    }
    let config = StreamableHttpClientTransportConfig::with_uri(url.to_owned())
        .reinit_on_expired_session(false)
        .max_json_response_size(super::MESSAGE_BYTES)
        .max_sse_event_size(super::MESSAGE_BYTES)
        .max_error_response_size(16384)
        .custom_headers(custom);
    Ok(StreamableHttpClientTransport::with_client(client, config))
}
