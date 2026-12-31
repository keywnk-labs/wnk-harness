//! Per-request measurements for hosts that need a cost ledger, including requests without usage.
//! Use [`Engine::with_usage_observer`] on a clone for one turn. Do not also sum [`crate::Event::Usage`].

use crate::llm::client::{InterruptedUsage, StepResponse};
use crate::llm::models::{Price, ResolvedModel};
use crate::{Engine, UsageKind};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Token counts reported by the provider. Cached tokens are part of the input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub total: Option<u64>,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cached: Option<u64>,
}

impl Tokens {
    /// Cost in hundred-millionths of a US dollar (one cent per million tokens).
    /// Keep this precision when adding requests and round only for display.
    pub fn cost(self, price: Price) -> Option<u128> {
        let input = self.input?;
        let cached = self.cached.unwrap_or_default().min(input);
        let charge = |n: u64, rate: u64| u128::from(n) * u128::from(rate);
        charge(input - cached, price.input)
            .checked_add(charge(cached, price.cached.unwrap_or(price.input)))?
            .checked_add(charge(self.output?, price.output))
    }
}

impl From<&StepResponse> for Tokens {
    fn from(reply: &StepResponse) -> Self {
        Self {
            total: reply.total_tokens,
            input: reply.prompt_tokens,
            output: reply.completion_tokens,
            cached: reply.cached_tokens,
        }
    }
}

/// One transport attempt. No prompts, URLs, headers or response content are retained.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    pub model: String,
    pub kind: UsageKind,
    pub window: u64,
    pub price: Option<Price>,
    pub tokens: Tokens,
    pub failed: bool,
}

impl Engine {
    /// Observe each completion, including retries, delegated work and manual compactions.
    /// Called synchronously, even for a cancelled request. The observer should return promptly.
    pub fn with_usage_observer(mut self, observe: impl Fn(Attempt) + Send + Sync + 'static) -> Self {
        self.observe = Some(Arc::new(observe));
        self
    }

    pub(crate) fn record_attempt(
        &self,
        model: &ResolvedModel,
        price: Option<Price>,
        kind: UsageKind,
        result: &anyhow::Result<StepResponse>,
    ) {
        let Some(observe) = &self.observe else { return };
        let tokens = match result {
            Ok(reply) => Tokens::from(reply),
            Err(err) => err.downcast_ref::<InterruptedUsage>().map(|e| e.tokens).unwrap_or_default(),
        };
        observe(Attempt {
            model: model.key.clone(),
            kind,
            window: model.context_window,
            price,
            tokens,
            failed: result.is_err(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_is_a_discount_on_input_and_never_adds_tokens() {
        let rate = Price { input: 100, output: 200, cached: Some(20) };
        let tokens = Tokens { input: Some(1000), output: Some(100), cached: Some(250), total: Some(1100) };
        assert_eq!(tokens.cost(rate), Some(100000));
        assert_eq!(tokens.cost(Price { cached: None, ..rate }), Some(120000));
        assert_eq!(Tokens { cached: Some(2000), ..tokens }.cost(rate), Some(40000));
        assert_eq!(Tokens { output: None, ..tokens }.cost(rate), None);
        assert_eq!(Tokens { input: None, ..tokens }.cost(rate), None);
        assert_eq!(tokens.cost(Price { input: 0, output: 0, cached: None }), Some(0));
        let max = u64::MAX;
        let huge = Tokens { input: Some(max), output: Some(max), ..Default::default() };
        assert_eq!(huge.cost(Price { input: max, output: max, cached: None }), None);
    }
}
