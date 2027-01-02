//! Retry a rejected request only while the client has no output to replay.
use std::time::{Duration, Instant};

use crate::Cancel;
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
struct Rejected {
    message: String,
    after: Option<Duration>,
}

pub(super) fn http(status: u16, message: String, after: Option<&str>) -> anyhow::Error {
    if status == 429 || (500..600).contains(&status) {
        let after = after.and_then(|s| {
            s.trim().parse().map(Duration::from_secs).ok().or_else(|| {
                let date = chrono::DateTime::parse_from_rfc2822(s).ok()?;
                Some((date.to_utc() - chrono::Utc::now()).to_std().unwrap_or_default())
            })
        });
        Rejected { message, after }.into()
    } else {
        anyhow::Error::msg(message)
    }
}

pub(super) fn event(event: &Value, started: bool) -> anyhow::Error {
    let err = &event["error"];
    let message =
        err["message"].as_str().or_else(|| event["message"].as_str()).unwrap_or("stream error from server").to_owned();
    if started {
        return anyhow::Error::msg(message);
    }
    let status =
        [&event["status"], &event["status_code"], &err["status"], &err["status_code"], &err["code"], &event["code"]]
            .iter()
            .find_map(|v| v.as_u64().and_then(|n| u16::try_from(n).ok()).or_else(|| v.as_str()?.parse().ok()))
            .unwrap_or_else(|| match err["type"].as_str().or(err["code"].as_str()).or(event["code"].as_str()) {
                Some("rate_limit_error" | "rate_limit_exceeded") => 429,
                Some("overloaded_error" | "server_error" | "api_error") => 503,
                _ => 0,
            });
    http(status, message, None)
}

pub(super) fn request<T>(cancel: &Cancel, send: impl FnMut() -> anyhow::Result<T>) -> anyhow::Result<T> {
    until(cancel, None, send)
}

pub(super) fn until<T>(
    cancel: &Cancel,
    deadline: Option<Instant>,
    mut send: impl FnMut() -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut stopped = None;
    for attempt in 0.. {
        super::client::check_running(cancel)?;
        let error = match send() {
            Ok(result) => return Ok(result),
            Err(error) => error,
        };
        let Some(rejection) = error.downcast_ref::<Rejected>().filter(|_| attempt < 3) else { return Err(error) };
        let backoff = Duration::from_millis(250 << attempt);
        let delay = rejection.after.unwrap_or_default().max(backoff);
        // A longer server-directed wait belongs to the caller. Never retry early.
        if delay > Duration::from_secs(60)
            || deadline.is_some_and(|end| end.saturating_duration_since(Instant::now()) <= delay)
        {
            return Err(error);
        }
        let rx = stopped.get_or_insert_with(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            cancel.on_cancel(move || {
                let _ = tx.send(());
            });
            rx
        });
        let _ = rx.recv_timeout(delay);
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backoff_stops_on_cancel_or_permanent_error() {
        for status in [400, 401, 429, 500, 503] {
            let cancel = Cancel::new();
            let mut n = 0;
            let result = request::<()>(&cancel, || {
                n += 1;
                if status >= 429 {
                    cancel.cancel();
                }
                Err(http(status, "refused".into(), Some("50")))
            });
            assert!(result.is_err());
            assert_eq!(n, 1);
        }
    }
}
