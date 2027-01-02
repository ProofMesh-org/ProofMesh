use super::tiers::{summary, TierConfig};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{Arc, RwLock};

/// Both scopes and derived data for one generation. No lock is held across
/// database calls, even when a claim needs a legacy receipt lookup.
pub struct TierSnapshot {
    pub(crate) config: TierConfig,
    pub(super) summary: Value,
    pub version: u64,
    pub digest: String,
    pub global_rule_count: usize,
    pub member_rule_count: usize,
    pub member_count: usize,
}

impl TierSnapshot {
    pub fn models(&self) -> &[pm_data::ModelTierRow] {
        &self.config.directory.models
    }

    /// Admin-only metadata. Excluded from public summaries and rule digests.
    pub fn admin_audit(&self) -> &[pm_data::ModelTierAuditRow] {
        &self.config.directory.audit
    }

    /// Build derived data off the request executor and outside the write lock.
    pub fn prepare(config: TierConfig) -> Self {
        let global = &config.tier_overrides;
        let members = &config.member_tier_overrides;
        // Ordered vectors and a BTreeMap give deterministic, unambiguous input.
        let bytes = serde_json::to_vec(&(global, members, &config.directory.models))
            .expect("tier strings serialize");
        Self {
            summary: summary(&config),
            version: 1,
            digest: hex::encode(Sha256::digest(bytes)),
            global_rule_count: global.len()
                + config
                    .directory
                    .models
                    .iter()
                    .filter(|m| {
                        matches!(m.source.as_str(), "override" | "routing_override")
                            && !global.iter().any(|(id, _)| id == &m.model_id)
                    })
                    .count(),
            member_rule_count: members.values().map(Vec::len).sum(),
            member_count: members.len(),
            config,
        }
    }
}

pub struct ModelTierResolver(RwLock<Arc<TierSnapshot>>);

impl Default for ModelTierResolver {
    fn default() -> Self {
        Self::new(TierConfig::default())
    }
}

impl ModelTierResolver {
    pub fn new(config: TierConfig) -> Self {
        Self(RwLock::new(Arc::new(TierSnapshot::prepare(config))))
    }

    pub fn snapshot(&self) -> Arc<TierSnapshot> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn publish(&self, mut next: TierSnapshot) -> Arc<TierSnapshot> {
        let mut current = self.0.write().unwrap_or_else(|e| e.into_inner());
        next.version = current.version + 1;
        let next = Arc::new(next);
        let old = std::mem::replace(&mut *current, next.clone());
        drop(current);
        drop(old);
        next
    }
}
