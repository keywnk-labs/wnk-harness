//! What a completed model request used, as its server reported it, and what that costs.
//! [`Event::Usage`](crate::Event::Usage) carries one [`Usage`] for each request: those of the
//! conversation, of its summaries and of delegated work. A request that failed reports none.

use crate::UsageKind;
use crate::llm::models::Price;
use serde::{Deserialize, Serialize};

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
