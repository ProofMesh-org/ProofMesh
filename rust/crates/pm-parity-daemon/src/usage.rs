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
    fn plus(self, other: Self) -> Self {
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
        self.records.len() < b.max_calls && self.charged.plus(reserve).fits(b)
    }
    fn record(&mut self, usage: ModelUsageRecord, b: &Budget) -> bool {
        let charge = usage.actual_usage.or(usage.estimated_usage);
        self.records.push(MeteredCall {
            actual_missing: usage.actual_usage.is_none(),
            usage,
        });
        let Some(charge) = charge else { return false };
        self.charged = self.charged.plus(charge);
        self.charged.fits(b) && self.records.len() <= b.max_calls
    }
    fn summary(&self) -> UsageSummary {
        let calls = self.records.len();
        let missing = self.records.iter().filter(|c| c.actual_missing).count();
        UsageSummary {
            calls,
            usage_missing_calls: missing,
            usage_completeness: if missing == calls {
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
                .reduce(TokenCostUsage::plus),
            estimated_totals: self
                .records
                .iter()
                .filter_map(|c| c.usage.estimated_usage)
                .reduce(TokenCostUsage::plus),
        }
    }
}
