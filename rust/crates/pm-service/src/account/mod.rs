//! Account, Prover instance, Personal Access Token (`pmt_`), GitHub Web session,
//! admin control, and schema migration handover services.
//!
//! Strictly free of SQL and HTTP framework dependencies; orchestrates domain
//! rules exclusively through `pm-data` repository traits.

mod admin;
pub mod web;

pub use admin::AdminControlService;

use crate::auth::{AuthCacheKind, NegativeAuthCache};
use pm_data::{AccountAdminRepository, AuthRepository, DataError, SchemaMigrationRepository};
use pm_domain::*;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Hashing, base64url, and pluggable secret generation
// ---------------------------------------------------------------------------

/// Compute `sha256(secret)` in lowercase hex.
pub fn sha256_hex(input: &str) -> String {
    hex::encode(Sha256::digest(input.as_bytes()))
}

/// Compute `sha256(name + "\0" + sql)` in lowercase hex.
pub fn migration_checksum(name: &str, sql: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(name.as_bytes());
    hasher.update(b"\0");
    hasher.update(sql.as_bytes());
    hex::encode(hasher.finalize())
}

/// RFC 4648 URL-safe base64 without padding (PKCE S256 & high-entropy tokens).
pub fn base64url_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        let b1 = if i + 1 < bytes.len() { bytes[i + 1] } else { 0 };
        let b2 = if i + 2 < bytes.len() { bytes[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < bytes.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        }
        if i + 2 < bytes.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        }
        i += 3;
    }
    out
}

/// Constant-time byte comparison for state/token equality checks.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub trait SecretGenerator: Send + Sync {
    fn random_bytes(&self, len: usize) -> Result<Vec<u8>, DomainError>;

    fn token_hex(&self, nbytes: usize) -> Result<String, DomainError> {
        Ok(hex::encode(self.random_bytes(nbytes)?))
    }

    fn token_urlsafe(&self, nbytes: usize) -> Result<String, DomainError> {
        Ok(base64url_no_pad(&self.random_bytes(nbytes)?))
    }
}

/// OS CSPRNG-backed secret generator via `getrandom`.
#[derive(Debug, Default)]
pub struct SystemSecretGenerator;

impl SecretGenerator for SystemSecretGenerator {
    fn random_bytes(&self, len: usize) -> Result<Vec<u8>, DomainError> {
        let mut buf = vec![0u8; len];
        getrandom::getrandom(&mut buf)
            .map_err(|e| DomainError::Internal(format!("OS CSPRNG unavailable: {e}")))?;
        Ok(buf)
    }
}

// ---------------------------------------------------------------------------
// 1. Schema migration handover verification
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct SchemaMigrationService<R> {
    repo: R,
}

impl<R: SchemaMigrationRepository> SchemaMigrationService<R> {
    pub fn new(repo: R) -> Self {
        Self { repo }
    }

    pub async fn verify_startup_migrations(
        &self,
        expected: &[MigrationDefinition],
        adopt_empty: bool,
    ) -> Result<MigrationCheckReport, DomainError> {
        let mut prev_ver = SCHEMA_MIGRATION_BASELINE_VERSION;
        for m in expected {
            if m.version <= prev_ver {
                return Err(DomainError::BadRequest(format!(
                    "migration versions must be strictly increasing after {prev_ver}: got {} ({})",
                    m.version, m.name
                )));
            }
            if m.name.trim().is_empty() {
                return Err(DomainError::BadRequest(format!(
                    "migration {} needs a non-empty name",
                    m.version
                )));
            }
            prev_ver = m.version;
        }

        let recorded = self
            .repo
            .list_recorded_migrations()
            .await
            .map_err(DataError::into_domain)?;

        let mut recorded_map: BTreeMap<i32, RecordedMigrationRecord> = BTreeMap::new();
        for row in &recorded {
            recorded_map.insert(row.version, row.clone());
        }

        let baseline_recorded = recorded_map.contains_key(&SCHEMA_MIGRATION_BASELINE_VERSION);
        let highest_version = recorded_map
            .keys()
            .next_back()
            .copied()
            .unwrap_or(SCHEMA_MIGRATION_BASELINE_VERSION);

        let mut adopted_checksums = Vec::new();
        let mut missing_versions = Vec::new();
        let expected_versions: BTreeSet<i32> = expected.iter().map(|m| m.version).collect();

        for def in expected {
            let current_checksum = migration_checksum(&def.name, &def.sql);
            match recorded_map.get(&def.version) {
                None => missing_versions.push(def.version),
                Some(rec) if rec.checksum.is_empty() && adopt_empty => {
                    if self
                        .repo
                        .adopt_migration_checksum(def.version, &current_checksum)
                        .await
                        .map_err(DataError::into_domain)?
                    {
                        adopted_checksums.push(def.version);
                    }
                }
                Some(rec) if rec.checksum == current_checksum => {}
                Some(rec) => {
                    return Err(DomainError::Conflict(format!(
                        "schema_migrations version {} was applied as '{}' (checksum {}) \
                         but this build defines it as '{}' (checksum {}). \
                         An applied migration must never be edited or renamed.",
                        def.version, rec.name, rec.checksum, def.name, current_checksum
                    )));
                }
            }
        }

        let ahead_versions = recorded_map
            .keys()
            .copied()
            .filter(|&v| v > SCHEMA_MIGRATION_BASELINE_VERSION && !expected_versions.contains(&v))
            .collect();

        Ok(MigrationCheckReport {
            baseline_recorded,
            highest_version,
            recorded,
            adopted_checksums,
            ahead_versions,
            missing_versions,
        })
    }
}

// ---------------------------------------------------------------------------
// 2. Prover instances service (/api/me/agents/*)
// ---------------------------------------------------------------------------

/// Resolve admission before entering any lease write transaction.
#[async_trait::async_trait]
pub trait MemberLeaseLimit: Send + Sync {
    async fn limit(&self, member: &str) -> Result<i64, DomainError>;
}

#[derive(Clone)]
pub struct ProverInstanceService<R> {
    repo: R,
    lease_limit: i64,
    member_limit: Option<Arc<dyn MemberLeaseLimit>>,
    secrets: Arc<dyn SecretGenerator>,
    expired_pulse_cache: Arc<NegativeAuthCache>,
}

impl<R: AccountAdminRepository> ProverInstanceService<R> {
    pub fn new(repo: R, lease_limit: i64) -> Self {
        Self {
            repo,
            lease_limit,
            member_limit: None,
            secrets: Arc::new(SystemSecretGenerator),
            expired_pulse_cache: Arc::new(NegativeAuthCache::default()),
        }
    }

    pub fn with_secrets(mut self, secrets: Arc<dyn SecretGenerator>) -> Self {
        self.secrets = secrets;
        self
    }

    pub fn with_member_limit(mut self, limit: Option<Arc<dyn MemberLeaseLimit>>) -> Self {
        self.member_limit = limit;
        self
    }

    /// Override the bounded negative cache used to drop repeated expired
    /// `prover_pulse` heartbeats before opening a read-write DB transaction.
    pub fn with_negative_cache(mut self, capacity: usize, ttl: Duration) -> Self {
        self.expired_pulse_cache = Arc::new(NegativeAuthCache::new(capacity, ttl));
        self
    }

    fn default_slot_one_agent_id(member_id: &str) -> String {
        let tag = sha256_hex(&format!("prover-slot-1:{}", member_id.to_ascii_lowercase()));
        format!("{member_id}:prover-1-{}", &tag[..8])
    }

    fn make_agent_id(&self, member_id: &str, slot: i32) -> Result<String, DomainError> {
        if slot == 1 {
            return Ok(Self::default_slot_one_agent_id(member_id));
        }
        Ok(format!(
            "{member_id}:prover-{slot}-{}",
            self.secrets.token_hex(4)?
        ))
    }

    pub async fn snapshot(
        &self,
        member_id: &str,
        activity: bool,
        now: f64,
    ) -> Result<ProverInstancesSnapshot, DomainError> {
        let default_agent = Self::default_slot_one_agent_id(member_id);
        let raw = self
            .repo
            .prover_snapshot_raw(member_id, &default_agent, activity, now)
            .await
            .map_err(DataError::into_domain)?;

        let mut lease_by_agent: BTreeMap<&str, &str> = BTreeMap::new();
        for l in &raw.active_leases {
            lease_by_agent.insert(l.claimed_by.as_str(), l.node_id.as_str());
        }

        let mut agents = Vec::with_capacity(raw.instances.len());
        let mut desired_count = 0usize;
        let mut online_count = 0usize;
        let mut solved_total = 0i64;

        for row in &raw.instances {
            if row.enabled {
                desired_count += 1;
            }
            let node_id = lease_by_agent
                .get(row.agent_id.as_str())
                .map(|s| (*s).to_string());
            let online = row.session_hash.is_some()
                && row
                    .last_seen_at
                    .is_some_and(|seen| seen > now - PROVER_HEARTBEAT_TTL_SECS);
            let status = if online {
                online_count += 1;
                if node_id.is_some() {
                    "working"
                } else {
                    "idle"
                }
            } else {
                "offline"
            };
            let (solved_hour, access_id) = if activity {
                let solved = raw
                    .solved_last_hour
                    .get(&row.agent_id)
                    .copied()
                    .unwrap_or(0);
                solved_total += solved;
                let aid = row.session_hash.as_deref().map(sha256_hex);
                (Some(solved), aid)
            } else {
                (None, None)
            };
            agents.push(ProverAgentView {
                slot: row.slot,
                agent_id: row.agent_id.clone(),
                enabled: row.enabled,
                status: status.to_string(),
                node_id,
                last_seen_at: row.last_seen_at,
                solved_hour,
                access_id,
            });
        }

        let lease_limit = match &self.member_limit {
            Some(provider) => provider.limit(member_id).await?,
            None => self.lease_limit,
        };
        Ok(ProverInstancesSnapshot {
            desired_count,
            max_instances: PROVER_MAX_INSTANCES,
            lease_limit,
            active_leases: raw.active_leases.len(),
            solving_count: raw
                .active_leases
                .len()
                .saturating_sub(raw.verifying.iter().filter(|v| v.quota_occupied).count()),
            verifying_count: raw.verifying.len(),
            remaining_leases: (lease_limit.max(0) as usize).saturating_sub(raw.active_leases.len()),
            verifying: raw.verifying,
            agents,
            online_count: activity.then_some(online_count),
            solved_hour: activity.then_some(solved_total),
        })
    }

    pub async fn configure(
        &self,
        member_id: &str,
        cmd: ProverConfigureCommand,
        now: f64,
    ) -> Result<ProverInstancesSnapshot, DomainError> {
        let mut pre_generated = Vec::new();
        match &cmd {
            ProverConfigureCommand::Count(count) => {
                if !(0..=PROVER_MAX_INSTANCES).contains(count) {
                    return Err(DomainError::BadRequest(format!(
                        "count must be an integer from 0 to {PROVER_MAX_INSTANCES}"
                    )));
                }
                for slot in 2..=(*count) {
                    pre_generated.push(self.make_agent_id(member_id, slot)?);
                }
            }
            ProverConfigureCommand::Stop(slots) => {
                if slots.is_empty() || slots.len() > PROVER_MAX_INSTANCES as usize {
                    return Err(DomainError::BadRequest(
                        "expected count or a list of slots to stop".into(),
                    ));
                }
                for &s in slots {
                    validate_prover_slot(s)?;
                }
            }
        }
        let default_agent = Self::default_slot_one_agent_id(member_id);
        self.repo
            .prover_configure(member_id, &cmd, &default_agent, &pre_generated)
            .await
            .map_err(|e| match e {
                DataError::NotFound(msg) => DomainError::BadRequest(msg),
                other => other.into_domain(),
            })?;
        self.snapshot(member_id, false, now).await
    }

    pub async fn attach(
        &self,
        member_id: &str,
        issuer_hash: &str,
        slot: i32,
        now: f64,
    ) -> Result<ProverAttachResult, DomainError> {
        let slot = validate_prover_slot(slot)?;
        let token = format!("{PROVER_SESSION_PREFIX}{}", self.secrets.token_urlsafe(32)?);
        let session_hash = sha256_hex(&token);
        let default_agent = Self::default_slot_one_agent_id(member_id);
        let agent_id = self
            .repo
            .prover_attach(
                member_id,
                issuer_hash,
                slot,
                &default_agent,
                &session_hash,
                now,
            )
            .await
            .map_err(DataError::into_domain)?;
        self.expired_pulse_cache
            .remove(AuthCacheKind::ProverPulse, &session_hash);
        Ok(ProverAttachResult { agent_id, token })
    }

    pub async fn revoke(
        &self,
        member_id: &str,
        agent_id: &str,
        access_id: &str,
        now: f64,
    ) -> Result<(), DomainError> {
        if agent_id.is_empty() || access_id.is_empty() {
            return Err(DomainError::BadRequest(
                "expected agent_id and access_id".into(),
            ));
        }
        let current = self
            .repo
            .prover_session_hash(member_id, agent_id)
            .await
            .map_err(DataError::into_domain)?;
        let Some(maybe_hash) = current else {
            return Err(DomainError::NotFound(agent_id.to_string()));
        };
        let Some(session_hash) = maybe_hash else {
            return Err(DomainError::Conflict("节点会话已变化，请刷新后重试".into()));
        };
        if !constant_time_eq(&sha256_hex(&session_hash), access_id) {
            return Err(DomainError::Conflict("节点会话已变化，请刷新后重试".into()));
        }
        self.repo
            .prover_revoke(member_id, agent_id, &session_hash, now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn pulse(
        &self,
        session_hash: &str,
        disconnect: bool,
        now: f64,
    ) -> Result<ProverPulseResult, DomainError> {
        if self
            .expired_pulse_cache
            .contains(AuthCacheKind::ProverPulse, session_hash, now)
        {
            return Err(DomainError::Forbidden("Prover session expired".into()));
        }
        match self.repo.prover_pulse(session_hash, disconnect, now).await {
            Ok(result) => {
                if result.stop {
                    // `prover_pulse` cleared `session_hash = NULL` in PG; cache
                    // immediately so straggler heartbeats skip RW transactions.
                    self.expired_pulse_cache
                        .insert(AuthCacheKind::ProverPulse, session_hash, now);
                }
                Ok(result)
            }
            Err(DataError::NotFound(msg)) => {
                self.expired_pulse_cache
                    .insert(AuthCacheKind::ProverPulse, session_hash, now);
                Err(DomainError::Forbidden(msg))
            }
            Err(other) => Err(other.into_domain()),
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Personal Access Token (`pmt_`) & admin token service
// ---------------------------------------------------------------------------

fn caller_allows_role(caller_roles: &BTreeSet<String>, requested: &str) -> bool {
    pm_domain::member_allows_role(caller_roles, requested)
}

#[derive(Clone)]
pub struct PatTokenService<R> {
    repo: R,
    secrets: Arc<dyn SecretGenerator>,
}

impl<R: AccountAdminRepository> PatTokenService<R> {
    pub fn new(repo: R) -> Self {
        Self {
            repo,
            secrets: Arc::new(SystemSecretGenerator),
        }
    }

    pub fn with_secrets(mut self, secrets: Arc<dyn SecretGenerator>) -> Self {
        self.secrets = secrets;
        self
    }

    pub async fn create_pat(
        &self,
        member_id: &str,
        caller_roles: &BTreeSet<String>,
        input: CreatePatInput,
        now: f64,
    ) -> Result<CreatedPat, DomainError> {
        let (params, token) =
            Self::prepare_pat(&*self.secrets, member_id, caller_roles, input, now)?;
        let pat = self
            .repo
            .create_member_token(&params, PAT_MAX_ACTIVE_PER_MEMBER)
            .await
            .map_err(DataError::into_domain)?;
        Ok(CreatedPat {
            pat,
            token,
            notice: PAT_CREATE_NOTICE.to_string(),
        })
    }

    fn prepare_pat(
        secrets: &dyn SecretGenerator,
        member_id: &str,
        caller_roles: &BTreeSet<String>,
        input: CreatePatInput,
        now: f64,
    ) -> Result<(InsertPatParams, String), DomainError> {
        let member_id = validate_member_id(member_id)?;
        let label = clean_peer_text(input.label.trim());
        if label.len() > 128 {
            return Err(DomainError::BadRequest(
                "invalid label (maximum 128 bytes)".into(),
            ));
        }
        if contains_proofmesh_secret(&label) {
            return Err(DomainError::BadRequest(
                "token label cannot contain credentials".into(),
            ));
        }
        if let Some(hours) = input.expires_hours {
            if !hours.is_finite() || !(0.01..=8760.0).contains(&hours) {
                return Err(DomainError::BadRequest(
                    "expires_hours must be between 0.01 and 8760".into(),
                ));
            }
        }
        let requested_roles = match input.roles {
            Some(roles) => roles,
            None => caller_roles.iter().cloned().collect(),
        };
        let (role, roles) = validate_member_roles(&requested_roles, None)?;
        if roles
            .iter()
            .any(|requested| !caller_allows_role(caller_roles, requested))
        {
            return Err(DomainError::Forbidden(
                "cannot create token with roles above caller grants".into(),
            ));
        }
        let token_id = format!("pat_{}", secrets.token_hex(6)?);
        let token = format!("{PAT_PREFIX}{}", secrets.token_urlsafe(32)?);
        let token_hint = secret_hint(&token);
        let expires_at = input.expires_hours.map(|h| now + h * 3600.0);
        let params = InsertPatParams {
            token_id,
            token_hash: sha256_hex(&token),
            token_hint,
            member_id: member_id.clone(),
            role,
            roles,
            label,
            created_by: member_id,
            created_at: now,
            expires_at,
        };
        Ok((params, token))
    }

    pub async fn list_own_pats(
        &self,
        member_id: &str,
        now: f64,
    ) -> Result<Vec<MemberPatRecord>, DomainError> {
        self.repo
            .list_member_tokens_for_member(member_id, now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn revoke_own_pat(
        &self,
        member_id: &str,
        token_id: &str,
        now: f64,
    ) -> Result<MemberPatRecord, DomainError> {
        self.repo
            .revoke_own_member_token(member_id, token_id, now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn list_member_tokens(
        &self,
        static_identities: &[(String, Vec<String>, String)],
        now: f64,
    ) -> Result<Vec<AdminMemberTokenRecord>, DomainError> {
        let mut items = self
            .repo
            .list_member_tokens(now)
            .await
            .map_err(DataError::into_domain)?;
        for (role, roles, member_id) in static_identities {
            let mut sorted_roles = roles.clone();
            sorted_roles.sort();
            items.push(AdminMemberTokenRecord {
                participant_worker_id: None,
                token_id: None,
                token_hint: "static".into(),
                label: String::new(),
                member_id: member_id.clone(),
                role: role.clone(),
                roles: sorted_roles,
                created_at: None,
                expires_at: None,
                revoked_at: None,
                last_used_at: None,
                active: true,
                source: "static".into(),
            });
        }
        Ok(items)
    }

    pub async fn revoke_member_token(
        &self,
        token_id: &str,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DomainError> {
        self.repo
            .revoke_member_token(token_id, now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn set_member_token_trusted(
        &self,
        token_id: &str,
        trusted: bool,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DomainError> {
        self.repo
            .set_member_token_trusted(token_id, trusted, now)
            .await
            .map_err(|e| match e {
                DataError::Conflict(msg) => DomainError::BadRequest(msg),
                other => other.into_domain(),
            })
    }

    pub async fn demote_quarantined_worker(
        &self,
        worker_id: &str,
        member_id_hint: Option<&str>,
        now: f64,
    ) -> Result<usize, DomainError> {
        self.repo
            .demote_tokens_for_quarantined_worker(worker_id, member_id_hint, now)
            .await
            .map_err(DataError::into_domain)
    }
}

// ---------------------------------------------------------------------------
// 4. GitHub Web OAuth flow, session, account & admin management service
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedGitHubFlow {
    pub state: String,
    pub code_challenge: String,
}

#[derive(Clone)]
pub struct GitHubAccountService<R> {
    repo: R,
    secrets: Arc<dyn SecretGenerator>,
}

impl<R> GitHubAccountService<R> {
    pub fn new(repo: R) -> Self {
        Self {
            repo,
            secrets: Arc::new(SystemSecretGenerator),
        }
    }

    pub fn with_secrets(mut self, secrets: Arc<dyn SecretGenerator>) -> Self {
        self.secrets = secrets;
        self
    }
}

impl<R: AccountAdminRepository> GitHubAccountService<R> {
    pub async fn begin_oauth_flow(
        &self,
        next: &str,
        now: f64,
    ) -> Result<StartedGitHubFlow, DomainError> {
        web::validate_next(next)?;
        let state = self.secrets.token_urlsafe(32)?;
        let verifier = self.secrets.token_urlsafe(48)?;
        let state_hash = sha256_hex(&state);
        self.repo
            .create_github_flow(
                &state_hash,
                &format!("{verifier}\n{next}"),
                now,
                now + GITHUB_FLOW_TTL_SECS,
            )
            .await
            .map_err(DataError::into_domain)?;
        let code_challenge = base64url_no_pad(&Sha256::digest(verifier.as_bytes()));
        Ok(StartedGitHubFlow {
            state,
            code_challenge,
        })
    }

    pub async fn consume_oauth_flow(
        &self,
        state: &str,
        cookie_state: &str,
        code: &str,
        now: f64,
    ) -> Result<(String, String), DomainError> {
        if state.is_empty()
            || cookie_state.is_empty()
            || !constant_time_eq(state, cookie_state)
            || code.is_empty()
        {
            return Err(DomainError::Forbidden("GitHub login state mismatch".into()));
        }
        let verifier = self
            .repo
            .consume_github_flow(&sha256_hex(state), now)
            .await
            .map_err(DataError::into_domain)?;
        let record = verifier
            .ok_or_else(|| DomainError::Forbidden("GitHub login expired or already used".into()))?;
        let (verifier, next) = record
            .split_once('\n')
            .unwrap_or((&record, "/auth/github/account#welcome"));
        web::validate_next(next)?;
        Ok((verifier.into(), next.into()))
    }

    pub async fn create_web_session(
        &self,
        github_id: i64,
        login: &str,
        reserved_members: &[String],
        now: f64,
    ) -> Result<String, DomainError> {
        self.create_web_session_with_registration(github_id, login, reserved_members, true, now)
            .await
    }

    pub async fn create_web_session_with_registration(
        &self,
        github_id: i64,
        login: &str,
        reserved_members: &[String],
        open_registration: bool,
        now: f64,
    ) -> Result<String, DomainError> {
        if github_id <= 0 || login.is_empty() {
            return Err(DomainError::BadRequest("invalid GitHub profile".into()));
        }
        let bearer = format!(
            "{GITHUB_WEB_TOKEN_PREFIX}{}",
            self.secrets.token_urlsafe(32)?
        );
        self.repo
            .create_github_session(
                &sha256_hex(&bearer),
                github_id,
                login,
                reserved_members,
                open_registration,
                now,
                now + GITHUB_SESSION_TTL_SECS,
            )
            .await
            .map_err(DataError::into_domain)?;
        Ok(bearer)
    }

    pub async fn logout(&self, bearer: &str) -> Result<bool, DomainError> {
        if bearer.is_empty() {
            return Ok(false);
        }
        self.repo
            .delete_github_session(&sha256_hex(bearer))
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn manage_github(&self, body: Value, now: f64) -> Result<Value, DomainError> {
        let data = body
            .as_object()
            .ok_or_else(|| DomainError::BadRequest("expected JSON object".into()))?;
        let action = if data.is_empty() {
            GitHubManagement::List
        } else if body["action"] == "search" {
            let query = body["query"]
                .as_str()
                .filter(|q| q.len() <= 512 && !q.contains('\0'))
                .ok_or_else(|| DomainError::BadRequest("invalid member query".into()))?;
            let offset = body["offset"]
                .as_i64()
                .filter(|n| *n >= 0)
                .ok_or_else(|| DomainError::BadRequest("invalid member offset".into()))?;
            let uid = data
                .get("github_id")
                .map(|id| {
                    id.as_i64()
                        .filter(|i| *i > 0)
                        .ok_or_else(|| DomainError::BadRequest("invalid GitHub ID".into()))
                })
                .transpose()?;
            GitHubManagement::Search {
                query: query.trim().to_owned(),
                offset,
                uid,
            }
        } else {
            let uid = body["github_id"]
                .as_i64()
                .filter(|i| *i > 0)
                .ok_or_else(|| DomainError::BadRequest("invalid GitHub ID".into()))?;
            let expected_roles = match body.get("expected_roles") {
                None | Some(Value::Null) => None,
                Some(val) => {
                    let parsed: Vec<String> = serde_json::from_value(val.clone())
                        .map_err(|_| DomainError::BadRequest("invalid expected_roles".into()))?;
                    let mut normalized = Vec::with_capacity(parsed.len());
                    for raw in &parsed {
                        let token = normalize_role_token(raw.as_str());
                        if !matches!(
                            token,
                            "prover"
                                | "planner"
                                | "admin"
                                | "verifier"
                                | "trusted_verifier"
                                | "draft_verifier"
                        ) {
                            return Err(DomainError::BadRequest("invalid expected_roles".into()));
                        }
                        normalized.push(token.to_string());
                    }
                    normalized.sort();
                    normalized.dedup();
                    Some(normalized)
                }
            };
            match body["action"].as_str() {
                Some("remove") => GitHubManagement::Membership {
                    uid,
                    roles: None,
                    expected_roles,
                },
                Some("roles") => {
                    let roles: Vec<String> = serde_json::from_value(body["roles"].clone())
                        .map_err(|_| DomainError::BadRequest("invalid member roles".into()))?;
                    GitHubManagement::Membership {
                        uid,
                        roles: Some(validate_member_roles(&roles, None)?.1),
                        expected_roles,
                    }
                }
                _ => return Err(DomainError::BadRequest("unknown github action".into())),
            }
        };
        self.repo
            .manage_github(action, now)
            .await
            .map_err(DataError::into_domain)
    }
}

impl<R: AccountAdminRepository + AuthRepository> GitHubAccountService<R> {
    pub async fn account_read(
        &self,
        bearer: &str,
        body: Value,
        now: f64,
    ) -> Result<GitHubAccountRead, DomainError> {
        let data = body
            .as_object()
            .ok_or_else(|| DomainError::BadRequest("expected JSON object".into()))?;
        if !data.is_empty() {
            return Err(DomainError::BadRequest(
                "account endpoint accepts an empty JSON object".into(),
            ));
        }
        if bearer.is_empty() {
            return Err(DomainError::Unauthorized("GitHub session expired".into()));
        }
        let session = self
            .repo
            .github_session(&sha256_hex(bearer), now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::Unauthorized("GitHub session expired".into()))?;
        let (member_id, roles, tier) = match &session.member {
            None => (None, Vec::new(), None),
            Some(member) if member.roles.is_empty() => {
                return Err(DomainError::Forbidden("team membership was removed".into()));
            }
            Some(member) => {
                let mut sorted = member.roles.clone();
                sorted.sort();
                let tier = Some(CanonicalRole::tier_for_roles(&sorted));
                (Some(member.member_id.clone()), sorted, tier)
            }
        };
        let (work, verifier_history) = match &member_id {
            Some(member) => self
                .repo
                .github_activity(member, now)
                .await
                .map_err(DataError::into_domain)?,
            None => (empty_github_work(), vec![]),
        };
        let credits = match &member_id {
            Some(member) => self
                .repo
                .member_internal_credits(member)
                .await
                .map_err(DataError::into_domain)?,
            None => None,
        };
        Ok(GitHubAccountRead {
            work,
            verifier_history,
            verifier_mode: "remote".into(),
            github_id: session.github_id,
            login: session.login,
            member_id,
            tier,
            roles,
            pending: None,
            devices: Vec::new(),
            credits,
        })
    }
}

#[cfg(test)]
mod w3_tests;

#[cfg(test)]
mod credits_tests {
    use super::*;
    use pm_domain::GitHubAccountRead;
    use serde_json::json;

    #[test]
    fn github_account_read_serializes_credits_only_when_present() {
        let without = GitHubAccountRead {
            work: empty_github_work(),
            verifier_history: vec![],
            verifier_mode: "remote".into(),
            github_id: 1,
            login: "ada".into(),
            member_id: Some("Ada".into()),
            tier: Some(CanonicalRole::Member),
            roles: vec!["prover".into()],
            pending: None,
            devices: vec![],
            credits: None,
        };
        let without_json = serde_json::to_value(&without).unwrap();
        assert!(without_json.get("credits").is_none());

        let with = GitHubAccountRead {
            credits: Some(json!({
                "internal": {
                    "score": 42.5,
                    "share_pct": 60.0,
                    "rank": 1
                }
            })),
            ..without
        };
        let with_json = serde_json::to_value(&with).unwrap();
        assert_eq!(with_json["credits"]["internal"]["score"], 42.5);
        assert_eq!(with_json["credits"]["internal"]["share_pct"], 60.0);
        assert_eq!(with_json["credits"]["internal"]["rank"], 1);
    }
}
