//! UTF-8 fragment accounting for Lean replans. The rendered module is checked
//! independently at merge, including imports, binders and generated syntax.
use serde::Serialize;

pub const MAX_TASK_SOURCE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ReplanBudget {
    pub current_bytes: u64,
    pub projected_bytes: u64,
}

impl ReplanBudget {
    pub fn recovering(self) -> bool {
        self.current_bytes > MAX_TASK_SOURCE_BYTES as u64
    }

    pub fn allowed(self) -> bool {
        if self.recovering() {
            self.projected_bytes < self.current_bytes
        } else {
            self.projected_bytes <= MAX_TASK_SOURCE_BYTES as u64
        }
    }

    /// Only a persisted multi-file task is exempt from the aggregate limit.
    /// Recovery always uses single_file, even if the estimated size suggests promotion.
    pub fn allowed_for_mode(self, merge_mode: &str) -> bool {
        merge_mode == crate::MERGE_MODE_MULTI_FILE || self.allowed()
    }

    pub fn rejection(self) -> String {
        let guidance = if self.recovering() {
            "Task exceeds 2 MiB. Each replan must strictly reduce total bytes. Shorten glue/helpers or replace a larger exclusive branch."
        } else {
            "Replan would exceed 2 MiB. Shorten glue/helpers or new declarations to fit the limit."
        };
        serde_json::json!({
            "ok": false, "error_code": "REPLAN_SOURCE_BUDGET_EXCEEDED",
            "current_bytes": self.current_bytes, "projected_bytes": self.projected_bytes,
            "limit_bytes": MAX_TASK_SOURCE_BYTES, "error": guidance,
            "hint": "Use inspect_task(view='overview', capacity_preview={}) to check reclaimable bytes."
        }).to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_over_limit_replans_may_finish_above_limit_and_must_shrink() {
        let limit = MAX_TASK_SOURCE_BYTES as u64;
        for (current_bytes, projected_bytes, allowed) in [
            (limit - 1, limit, true),
            (limit - 1, limit + 1, false),
            (limit, limit, true),
            (limit, limit + 1, false),
            (limit + 2, limit + 1, true),
            (limit + 1, limit + 1, false),
            (limit + 1, limit + 2, false),
            (limit + 1, limit, true),
            (2_200_000, 2_140_000, true),
            (2_140_000, 2_080_000, true),
        ] {
            let budget = ReplanBudget {
                current_bytes,
                projected_bytes,
            };
            assert_eq!(budget.allowed(), allowed, "{budget:?}");
        }
    }
}
