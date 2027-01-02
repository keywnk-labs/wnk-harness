//! What a completed model request used, as its server reported it, and what that costs.
//! [`Event::Usage`](crate::Event::Usage) carries one [`Usage`] for each request: those of the
//! conversation, of its summaries and of delegated work. A request that failed reports none.

use crate::UsageKind;
use crate::llm::models::Price;
use serde::{Deserialize, Serialize};

/// How many of the units of [`Tokens::cost`] make one US dollar.
pub const COST_PER_DOLLAR: u128 = 100_000_000;

/// Token counts reported by the provider. Cached tokens are part of the input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub total: Option<u64>,
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub cached: Option<u64>,
    /// Tokens used to write a cache entry, also part of input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write: Option<u64>,
}

impl Tokens {
    /// Cost in hundred-millionths of a US dollar ([`COST_PER_DOLLAR`]: one cent per million tokens).
    /// Keep this precision when adding requests and round only for display.
    pub fn cost(self, price: Price) -> Option<u128> {
        let (input, cached) = (self.input?, self.cached.unwrap_or_default());
        let charge = |n: u64, rate: u64| u128::from(n) * u128::from(rate);
        let written = self.cache_write.unwrap_or(0);
        let regular = input.checked_sub(cached)?.checked_sub(written)?;
        let prompt = charge(regular, price.input)
            + charge(cached, price.cached.unwrap_or(price.input))
            + charge(written, price.cache_write.unwrap_or(price.input));
        prompt.checked_add(charge(self.output?, price.output))
    }
}

/// One completed request. No prompts, URLs, headers or response content are retained.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// `provider/model-id`.
    pub model: String,
    pub kind: UsageKind,
    /// The context window of the model, to measure the conversation against.
    pub window: u64,
    /// The price that applied to this request.
    pub price: Option<Price>,
    pub tokens: Tokens,
}

/// What one turn may still cost, with its summaries and the work it delegates
/// ([`Engine::with_budget`](crate::Engine::with_budget)). A charge is known only after the
/// provider reports usage. What cannot be counted ends the turn: it is never taken as free.
pub(crate) struct Budget(std::sync::Mutex<u128>);

impl Budget {
    pub fn new(max: u128) -> Self {
        Self(std::sync::Mutex::new(max))
    }

    /// Whether a request to `model`, or a tool, may start.
    pub fn open(&self, model: &crate::llm::models::ResolvedModel) -> anyhow::Result<()> {
        let mut left = crate::util::lock(&self.0);
        if model.price.is_none() {
            *left = 0;
            anyhow::bail!("The turn budget needs a price for {}", model.key)
        }
        anyhow::ensure!(*left > 0, "Reached the turn budget. No further requests or tools will run.");
        Ok(())
    }

    /// Take what a request to `model` used, and say whether anything is left.
    pub fn charge(&self, model: &crate::llm::models::ResolvedModel, tokens: Tokens) -> anyhow::Result<()> {
        if let Some(cost) = model.price.and_then(|rate| tokens.cost(rate)) {
            let mut left = crate::util::lock(&self.0);
            *left = left.saturating_sub(cost);
        } else if model.price.is_some() {
            *crate::util::lock(&self.0) = 0;
            anyhow::bail!("The turn budget needs input and output usage from {}", model.key)
        }
        self.open(model)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_is_a_discount_on_input_and_never_adds_tokens() {
        let rate = Price { cache_write: None, input: 100, output: 200, cached: Some(20) };
        let tokens =
            Tokens { cache_write: None, input: Some(1000), output: Some(100), cached: Some(250), total: Some(1100) };
        assert_eq!(tokens.cost(rate), Some(100000));
        assert_eq!(tokens.cost(Price { cached: None, ..rate }), Some(120000));
        assert_eq!(Tokens { output: None, ..tokens }.cost(rate), None);
        assert_eq!(Tokens { input: None, ..tokens }.cost(rate), None);
        assert_eq!(tokens.cost(Price { cache_write: None, input: 0, output: 0, cached: None }), Some(0));
    }
}
