use super::redact::{redact, scrub};
use super::tier_resolver::{ModelTierResolver, TierSnapshot};
use super::tiers::{self, tier_catalog_payload};
use crate::auth::AuthContext;
use pm_domain::DomainError;
use serde_json::Value;
use std::sync::Arc;

/// The HTTP and MCP readers share the host's rules and redaction inputs.
#[derive(Clone, Default)]
pub struct ModelTierCatalog {
    pub(crate) resolver: Arc<ModelTierResolver>,
    pub(super) secrets: Arc<[String]>,
}

impl std::fmt::Debug for ModelTierCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let snapshot = self.snapshot();
        f.debug_struct("ModelTierCatalog")
            .field("version", &snapshot.version)
            .finish_non_exhaustive()
    }
}

impl ModelTierCatalog {
    pub(crate) fn snapshot(&self) -> Arc<TierSnapshot> {
        self.resolver.snapshot()
    }

    /// A nonempty list is essential: the repository interprets an empty
    /// list as unrestricted. U and C share the minimum rank.
    pub(crate) fn eligible_minima(
        &self,
        auth: &AuthContext,
        model_id: &str,
    ) -> Result<Vec<String>, DomainError> {
        let snapshot = self.snapshot();
        self.eligible_minima_for_snapshot(auth, model_id, &snapshot)
    }

    pub(crate) fn eligible_minima_for_snapshot(
        &self,
        auth: &AuthContext,
        model_id: &str,
        snapshot: &TierSnapshot,
    ) -> Result<Vec<String>, DomainError> {
        let model = self.checked_model(model_id)?;
        let tier = snapshot.config.tier_for(
            &model,
            auth.member_id.as_deref().filter(|_| auth.authenticated()),
        );
        Ok(["C", "B", "A", "S"]
            .into_iter()
            .filter(|minimum| tiers::tier_rank(minimum) <= tiers::tier_rank(&tier))
            .map(str::to_owned)
            .collect())
    }

    fn checked_model(&self, id: &str) -> Result<String, DomainError> {
        let normalized = tiers::normalize_model_id(id)?;
        if self.contains_credential(id) {
            return Err(DomainError::BadRequest("invalid model_id".into()));
        }
        Ok(normalized)
    }

    pub(crate) fn contains_credential(&self, text: &str) -> bool {
        scrub(text, &self.secrets) != text
    }

    // Each transport authorizes the caller separately. Prover instances may
    // use the MCP tool even though they cannot access dashboard routes.
    pub(crate) fn query(
        &self,
        auth: &AuthContext,
        model_id: Option<&str>,
    ) -> Result<Value, DomainError> {
        let snapshot = self.snapshot();
        let rules = snapshot
            .config
            .rules(auth.member_id.as_deref().filter(|_| auth.authenticated()));
        let mut value = tier_catalog_payload(&rules);
        if let Some(id) = model_id {
            let normalized = self.checked_model(id)?;
            value["classification"] = tiers::classify_model(&normalized, &rules);
        }
        redact(&mut value, &self.secrets);
        Ok(value)
    }
}
