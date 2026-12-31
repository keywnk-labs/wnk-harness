//! Endpoint metadata is advisory. Refresh on an explicit connection test or
//! on the turn worker. A menu never needs to wait for a server: it shows
//! what the provider answered last, however long ago that was.
use super::models::{Endpoint, ProviderSpec};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Metadata {
    pub id: String,
    pub window: Option<u64>,
    pub output: Option<u32>,
    pub vision: Option<bool>,
    pub parameters: Option<String>,
    pub quantization: Option<String>,
}

pub(super) fn parse(data: &Value, running: Option<&Value>) -> Vec<Metadata> {
    data["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let id = row["id"].as_str()?;
            let loaded = running
                .and_then(|v| v["models"].as_array())
                .into_iter()
                .flatten()
                .find(|m| m["name"] == id || m["model"] == id);
            let limits = |names: &[&str]| names.iter().filter_map(|&name| row[name].as_u64()).filter(|&x| x > 0).min();
            let details = &loaded.unwrap_or(row)["details"];
            let window = loaded
                .and_then(|m| m["context_length"].as_u64())
                .filter(|&n| n > 0)
                .or_else(|| limits(&["max_model_len", "context_length", "context_window"]));
            let vision = row["vision"]
                .as_bool()
                .or_else(|| row["architecture"]["input_modalities"].as_array().map(|a| a.iter().any(|s| s == "image")));
            Some(Metadata {
                id: id.into(),
                window,
                vision,
                output: limits(&["max_output_tokens", "max_completion_tokens"]).and_then(|n| n.try_into().ok()),
                parameters: details["parameter_size"].as_str().map(String::from),
                quantization: details["quantization_level"].as_str().map(String::from),
            })
        })
        .collect()
}

/// How long an answer counts as new. A deployment can be loaded again with other limits.
pub(crate) const FRESH: Duration = Duration::from_secs(300);
/// How long after a provider did not answer it is asked again. One turn asks more than once,
/// and each asking waits as long as it takes to give up on a server that is not there.
pub(crate) const RETRY: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(crate) struct Catalog(Mutex<HashMap<String, Entry>>);
struct Entry {
    endpoint: Endpoint,
    asked: Instant,
    /// Whether it answered when it was asked last. `models` is what it answered last, then or before.
    answered: bool,
    models: Vec<Metadata>,
}

impl Catalog {
    pub fn save(&self, name: &str, endpoint: Endpoint, models: Vec<Metadata>) {
        let entry = Entry { endpoint, asked: Instant::now(), answered: true, models };
        crate::util::lock(&self.0).insert(name.into(), entry);
    }

    /// The provider did not answer. What it answered before stays: a server that is away for a
    /// moment still has the limits it had.
    pub fn missed(&self, name: &str, endpoint: Endpoint) {
        let mut entries = crate::util::lock(&self.0);
        let before = entries.remove(name).filter(|e| e.endpoint == endpoint).map(|e| e.models);
        let entry = Entry { endpoint, asked: Instant::now(), answered: false, models: before.unwrap_or_default() };
        entries.insert(name.into(), entry);
    }

    /// Whether the provider is to be asked now: it was not asked at this endpoint, or long enough ago.
    pub fn is_due(&self, name: &str, endpoint: &Endpoint) -> bool {
        let entries = crate::util::lock(&self.0);
        let Some(entry) = entries.get(name).filter(|e| &e.endpoint == endpoint) else { return true };
        entry.asked.elapsed() >= if entry.answered { FRESH } else { RETRY }
    }

    /// Lay what the provider answered last over what is configured. Its age only says when to
    /// ask again (`is_due`): an old answer is better known than none.
    pub fn apply(&self, name: &str, provider: &mut ProviderSpec, endpoint: &Endpoint) {
        let entries = crate::util::lock(&self.0);
        let Some(entry) = entries.get(name).filter(|e| &e.endpoint == endpoint) else { return };
        for model in &mut provider.models {
            let Some(meta) = entry.models.iter().find(|m| m.id == model.id) else { continue };
            if let Some(window) = meta.window {
                model.context_window = Some(model.context_window.map_or(window, |cap| cap.min(window)));
            }
            if let Some(output) = meta.output {
                model.max_tokens = Some(model.max_tokens.map_or(output, |cap| cap.min(output)));
            }
            model.vision = model.vision.or(meta.vision);
            model.detected = Some(meta.clone());
        }
    }

    /// As if `by` more had passed since the provider was asked.
    #[cfg(test)]
    pub(crate) fn age(&self, name: &str, by: Duration) {
        crate::util::lock(&self.0).get_mut(name).expect("asked").asked -= by;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn loaded_capacity_wins_and_plain_ids_remain_unknown() {
        let rows = json!({"data":[{"id":"a","max_model_len":65536},{"id":"b"},{"id":"c","max_model_len":128000}]});
        let running = json!({"models":[{"name":"a","context_length":4096,"details":{"parameter_size":"30B"}}]});
        let list = parse(&rows, Some(&running));
        assert_eq!(list[0].window, Some(4096));
        assert_eq!(list[0].parameters.as_deref(), Some("30B"));
        assert_eq!(list[1].window, None);
        assert_eq!(parse(&rows, None)[2].window, Some(128000));
    }
    #[test]
    fn discovery_caps_but_does_not_raise_user_limits_or_cross_endpoints() {
        let cache = Catalog::default();
        let mut provider = ProviderSpec::default();
        provider.models.push(super::super::models::ModelSpec {
            id: "a".into(),
            context_window: Some(64000),
            max_tokens: Some(200),
            ..Default::default()
        });
        let mut endpoint = provider.endpoint(&|_| None);
        cache.save(
            "p",
            endpoint.clone(),
            parse(&json!({"data":[{"id":"a","max_model_len":32000,"max_output_tokens":500,"vision":true}]}), None),
        );
        let configured = provider.clone();
        cache.apply("p", &mut provider, &endpoint);
        assert!(!cache.is_due("p", &endpoint));
        assert_eq!(provider.models[0].context_window, Some(32000));
        assert_eq!(provider.models[0].max_tokens, Some(200));
        assert_eq!(provider.models[0].vision, Some(true));
        endpoint.base_url.push('2');
        let mut elsewhere = configured;
        cache.apply("p", &mut elsewhere, &endpoint);
        assert_eq!(elsewhere.models[0].context_window, Some(64000));
        assert!(cache.is_due("p", &endpoint));
    }

    #[test]
    fn an_old_answer_still_applies_and_a_provider_that_was_away_is_asked_again_soon() {
        let cache = Catalog::default();
        let mut provider = ProviderSpec::default();
        provider.models.push(super::super::models::ModelSpec { id: "a".into(), ..Default::default() });
        let endpoint = provider.endpoint(&|_| None);
        let answer = parse(&json!({"data":[{"id":"a","max_model_len":131072,"vision":true}]}), None);
        cache.save("p", endpoint.clone(), answer);
        cache.age("p", FRESH);
        // Due again, and until it answers the model can still be sent images.
        assert!(cache.is_due("p", &endpoint));
        cache.missed("p", endpoint.clone());
        assert!(!cache.is_due("p", &endpoint));
        cache.apply("p", &mut provider, &endpoint);
        assert_eq!((provider.models[0].context_window, provider.models[0].vision), (Some(131072), Some(true)));
        cache.age("p", RETRY);
        assert!(cache.is_due("p", &endpoint));
    }
}
