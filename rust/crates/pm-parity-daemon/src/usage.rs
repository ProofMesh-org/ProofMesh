//! Provider-neutral metering. Costs are integer micro-USD. Only the budget
//! projection may fall back to an estimate, never the actual ledger.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenCostUsage {
    pub tokens: u64,
    pub cost_micros: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModelUsageRecord {
    pub actual_usage: Option<TokenCostUsage>,
    pub estimated_usage: Option<TokenCostUsage>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    pub max_calls: usize,
    pub max_tokens: u64,
    pub max_cost_micros: u64,
}

#[derive(Serialize)]
pub struct UsageSummary {
    pub calls: usize,
    pub usage_missing_calls: usize,
    pub usage_completeness: &'static str,
    pub actual_totals: Option<TokenCostUsage>,
    pub estimated_totals: Option<TokenCostUsage>,
}
pub trait UsageTracker {
    fn can_start(&self, budget: &Budget, reserve: TokenCostUsage) -> bool;
    /// Always retain the response, even when it exhausts the reservation.
    fn record(&mut self, record: ModelUsageRecord, budget: &Budget) -> bool;
    fn summary(&self) -> UsageSummary;
}

#[derive(Default, Serialize)]
pub struct Ledger {
    records: Vec<MeteredCall>,
    #[serde(skip)]
    charged: TokenCostUsage,
}
#[derive(Serialize)]
struct MeteredCall {
    #[serde(flatten)]
    usage: ModelUsageRecord,
    actual_missing: bool,
}
impl TokenCostUsage {
    fn checked_plus(self, other: Self) -> Option<Self> {
        Some(Self {
            tokens: self.tokens.checked_add(other.tokens)?,
            cost_micros: self.cost_micros.checked_add(other.cost_micros)?,
        })
    }
    fn plus_saturating(self, other: Self) -> Self {
        Self {
            tokens: self.tokens.saturating_add(other.tokens),
            cost_micros: self.cost_micros.saturating_add(other.cost_micros),
        }
    }
    fn fits(self, b: &Budget) -> bool {
        self.tokens <= b.max_tokens && self.cost_micros <= b.max_cost_micros
    }
}
impl UsageTracker for Ledger {
    fn can_start(&self, b: &Budget, reserve: TokenCostUsage) -> bool {
        self.records.len() < b.max_calls
            && self
                .charged
                .checked_plus(reserve)
                .is_some_and(|t| t.fits(b))
    }
    fn record(&mut self, usage: ModelUsageRecord, b: &Budget) -> bool {
        let charge = usage.actual_usage.or(usage.estimated_usage);
        self.records.push(MeteredCall {
            actual_missing: usage.actual_usage.is_none(),
            usage,
        });
        let Some(charge) = charge else { return false };
        match self.charged.checked_plus(charge) {
            Some(next) => {
                self.charged = next;
                self.charged.fits(b) && self.records.len() <= b.max_calls
            }
            None => {
                self.charged = TokenCostUsage {
                    tokens: u64::MAX,
                    cost_micros: u64::MAX,
                };
                false
            }
        }
    }
    fn summary(&self) -> UsageSummary {
        let calls = self.records.len();
        let missing = self.records.iter().filter(|c| c.actual_missing).count();
        UsageSummary {
            calls,
            usage_missing_calls: missing,
            usage_completeness: if calls == 0 {
                "none"
            } else if missing == calls {
                "missing"
            } else if missing == 0 {
                "complete"
            } else {
                "partial"
            },
            actual_totals: self
                .records
                .iter()
                .filter_map(|c| c.usage.actual_usage)
                .reduce(TokenCostUsage::plus_saturating),
            estimated_totals: self
                .records
                .iter()
                .filter_map(|c| c.usage.estimated_usage)
                .reduce(TokenCostUsage::plus_saturating),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_cannot_bypass_max_budget_and_zero_calls_reports_none() {
        let budget = Budget {
            max_calls: 10,
            max_tokens: u64::MAX,
            max_cost_micros: u64::MAX,
        };
        let mut ledger = Ledger::default();
        assert_eq!(ledger.summary().usage_completeness, "none");
        let big = TokenCostUsage {
            tokens: u64::MAX,
            cost_micros: 1,
        };
        let one = TokenCostUsage {
            tokens: 1,
            cost_micros: 0,
        };
        assert!(ledger.can_start(&budget, big));
        assert!(ledger.record(
            ModelUsageRecord {
                actual_usage: Some(big),
                estimated_usage: None,
            },
            &budget,
        ));
        assert!(!ledger.can_start(&budget, one));
        assert!(!ledger.record(
            ModelUsageRecord {
                actual_usage: Some(one),
                estimated_usage: None,
            },
            &budget,
        ));
    }
}
