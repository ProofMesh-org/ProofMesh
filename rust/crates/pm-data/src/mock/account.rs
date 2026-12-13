//! In-memory mock repository for Phase 4 account, Prover instance, invite/token,
//! GitHub OAuth/device/audit, global notice, runtime settings CAS, and schema migrations.

use crate::{AccountAdminRepository, AuthRepository, DataError, SchemaMigrationRepository};
use async_trait::async_trait;
use pm_domain::*;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone)]
pub struct MockInviteRow {
    pub record: InviteRecord,
    pub code_hash: String,
}

#[derive(Debug, Clone)]
pub struct MockTokenRow {
    pub record: AdminMemberTokenRecord,
    pub token_hash: String,
}

#[derive(Debug, Clone)]
pub struct MockGitHubDeviceRow {
    pub id: i64,
    pub github_id: i64,
    pub name: String,
    pub role: String,
    pub token_hash: String,
}

#[derive(Debug, Clone)]
pub struct MockGitHubSessionRow {
    pub session_hash: String,
    pub github_id: i64,
    pub login: String,
    pub expires_at: f64,
}

#[derive(Debug, Clone)]
pub struct MockNoticeRow {
    pub record: SiteNoticeRecord,
    pub revoked_at: Option<f64>,
    pub revoked_by: Option<String>,
}

#[derive(Default)]
pub struct MockAccountState {
    pub migrations: BTreeMap<i32, RecordedMigrationRecord>,
    pub maintenance: MaintenanceState,
    pub prover_instances: BTreeMap<(String, i32), ProverInstanceRow>,
    pub active_leases: Vec<ProverLeaseEntry>,
    pub solved_last_hour: BTreeMap<(String, String), i64>,
    pub released_agents: Vec<String>,
    pub invites: BTreeMap<String, MockInviteRow>,
    pub tokens: BTreeMap<String, MockTokenRow>,
    pub worker_trusted: BTreeMap<String, bool>,
    pub github_policy_enabled: bool,
    pub github_legacy_deadline: Option<f64>,
    pub existing_github_members: BTreeSet<String>,
    pub existing_task_planners: BTreeSet<String>,
    pub github_flows: BTreeMap<String, (String, f64)>,
    pub github_sessions: BTreeMap<String, MockGitHubSessionRow>,
    pub github_member_logins: BTreeMap<i64, String>,
    pub github_members: BTreeMap<i64, GitHubMemberRecord>,
    pub github_devices: BTreeMap<i64, MockGitHubDeviceRow>,
    /// Pending binding requests: `github_id -> member_id` (account read `pending`).
    pub pending: BTreeMap<i64, (String, serde_json::Value)>,
    pub github_requests: BTreeMap<i64, String>,
    pub github_audit: Vec<GitHubAuditEntry>,
    pub notices: Vec<MockNoticeRow>,
    pub next_notice_id: i64,
}

#[derive(Clone, Default)]
pub struct MockAccountRepo {
    state: Arc<RwLock<MockAccountState>>,
}

impl MockAccountRepo {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn seed(&self, f: impl FnOnce(&mut MockAccountState)) {
        f(&mut self.state.write().expect("mock account lock"));
    }

    pub fn inspect<R>(&self, f: impl FnOnce(&MockAccountState) -> R) -> R {
        f(&self.state.read().expect("mock account lock"))
    }
}

fn ensure_slots_mem(
    state: &mut MockAccountState,
    member_id: &str,
    default_agent_id: &str,
) -> Vec<ProverInstanceRow> {
    let has_any = state.prover_instances.keys().any(|(m, _)| m == member_id);
    if !has_any {
        state.prover_instances.insert(
            (member_id.to_string(), 1),
            ProverInstanceRow {
                member_id: member_id.to_string(),
                slot: 1,
                agent_id: default_agent_id.to_string(),
                enabled: true,
                session_hash: None,
                issuer_hash: None,
                last_seen_at: None,
            },
        );
    }
    state
        .prover_instances
        .iter()
        .filter(|((m, _), _)| m == member_id)
        .map(|(_, row)| row.clone())
        .collect()
}

fn release_agent_mem(state: &mut MockAccountState, agent_id: &str) {
    state.released_agents.push(agent_id.to_string());
    state.active_leases.retain(|l| l.claimed_by != agent_id);
}

#[async_trait]
impl SchemaMigrationRepository for MockAccountRepo {
    async fn list_recorded_migrations(&self) -> Result<Vec<RecordedMigrationRecord>, DataError> {
        let state = self.state.read().expect("mock account lock");
        Ok(state.migrations.values().cloned().collect())
    }

    async fn adopt_migration_checksum(
        &self,
        version: i32,
        checksum: &str,
    ) -> Result<bool, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        if let Some(row) = state.migrations.get_mut(&version) {
            if row.checksum.is_empty() {
                row.checksum = checksum.to_string();
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn create_github_device_mem(
    state: &mut MockAccountState,
    github_id: i64,
    name: &str,
    role: &str,
    token_hash: &str,
) {
    let existing = state
        .github_devices
        .iter()
        .find(|(_, d)| d.github_id == github_id && d.name == name && d.role == role)
        .map(|(id, _)| *id);
    if let Some(id) = existing {
        if let Some(row) = state.github_devices.get_mut(&id) {
            row.token_hash = token_hash.to_string();
        }
    } else {
        let id = state.github_devices.keys().max().map_or(1, |key| *key + 1);
        state.github_devices.insert(
            id,
            MockGitHubDeviceRow {
                id,
                github_id,
                name: name.to_string(),
                role: role.to_string(),
                token_hash: token_hash.to_string(),
            },
        );
    }
}

fn release_github_device_replacement_mem(
    state: &mut MockAccountState,
    github_id: i64,
    name: &str,
    role: &str,
) {
    let Some(old) = state
        .github_devices
        .values()
        .find(|d| d.github_id == github_id && d.name == name && d.role == role)
        .map(|d| d.token_hash.clone())
    else {
        return;
    };
    let agents: Vec<String> = state
        .prover_instances
        .values()
        .filter(|i| i.issuer_hash.as_deref() == Some(old.as_str()))
        .map(|i| i.agent_id.clone())
        .collect();
    for agent in agents {
        release_agent_mem(state, &agent);
    }
    for instance in state.prover_instances.values_mut() {
        if instance.issuer_hash.as_deref() == Some(old.as_str()) {
            instance.session_hash = None;
            instance.issuer_hash = None;
        }
    }
}

#[async_trait]
impl AccountAdminRepository for MockAccountRepo {
    async fn join_github(
        &self,
        p: &GitHubJoinParams,
        reserved: &[String],
    ) -> Result<GitHubMembership, DataError> {
        let mut s = self.state.write().unwrap();
        let session = s
            .github_sessions
            .get(&p.session_hash)
            .filter(|x| x.expires_at > p.now)
            .ok_or(DataError::InvalidGitHubSession)?
            .clone();
        let uid = session.github_id;
        let current = if let Some(m) = s.github_members.get(&uid) {
            if p.bind_only || m.member_id != p.member_id {
                return Err(DataError::Conflict("GitHub account already bound".into()));
            }
            if m.roles.is_empty() {
                return Err(DataError::NotFound("team membership was removed".into()));
            }
            m.roles.clone()
        } else {
            let taken = |m: &String| m.eq_ignore_ascii_case(&p.member_id);
            if (!p.bind_only && s.github_requests.contains_key(&uid))
                || reserved.iter().any(taken)
                || s.github_members.values().any(|m| taken(&m.member_id))
                || s.tokens.values().any(|m| taken(&m.record.member_id))
                || s.github_requests
                    .iter()
                    .any(|(id, m)| *id != uid && taken(m))
                || s.existing_task_planners.iter().any(taken)
                || s.existing_github_members.iter().any(taken)
            {
                return Err(DataError::Conflict(
                    "member_id is already registered".into(),
                ));
            }
            vec![]
        };
        let roles = if p.bind_only {
            let invite = s
                .invites
                .values_mut()
                .find(|i| {
                    Some(&i.code_hash) == p.code_hash.as_ref()
                        && i.record.revoked_at.is_none()
                        && i.record.expires_at.is_none_or(|t| t > p.now)
                        && i.record.uses_count < i.record.max_uses
                })
                .ok_or_else(|| {
                    DataError::NotFound("invalid, expired, or exhausted invite code".into())
                })?;
            let roles =
                crate::repo::binding_roles(&invite.record.role, &invite.record.roles, &p.roles)?;
            invite.record.uses_count += 1;
            roles
        } else {
            extend_member_roles(&current, &p.roles)
        };
        let adding = roles.iter().any(|r| r == "planner" && !current.contains(r));
        if !p.bind_only
            && roles.iter().any(|r| !current.contains(r))
            && (adding || !p.open_registration)
        {
            let inv = s
                .invites
                .values_mut()
                .find(|i| {
                    Some(&i.code_hash) == p.code_hash.as_ref()
                        && i.record.revoked_at.is_none()
                        && i.record.expires_at.is_none_or(|t| t > p.now)
                        && i.record.uses_count < i.record.max_uses
                        && (i.record.role == "planner" || (!adding && i.record.role == "prover"))
                        && i.record.roles.as_slice() == std::slice::from_ref(&i.record.role)
                })
                .ok_or_else(|| {
                    DataError::NotFound("valid invitation required for requested roles".into())
                })?;
            inv.record.uses_count += 1;
        }
        if current.is_empty() {
            s.github_members.insert(
                uid,
                GitHubMemberRecord {
                    github_id: uid,
                    login: session.login,
                    member_id: p.member_id.clone(),
                    roles: roles.clone(),
                    joined_at: p.now,
                    legacy_blocked: false,
                },
            );
            s.github_requests.remove(&uid);
            s.pending.remove(&uid);
            s.audit(
                &uid.to_string(),
                "bind",
                Some(uid),
                Some(p.member_id.clone()),
                p.now,
            );
        } else {
            s.github_members.get_mut(&uid).unwrap().roles = roles.clone();
        }
        Ok(GitHubMembership {
            member_id: p.member_id.clone(),
            roles,
        })
    }

    async fn github_activity(
        &self,
        _: &str,
        _: bool,
        _: f64,
        _: f64,
    ) -> Result<(serde_json::Value, Vec<serde_json::Value>), DataError> {
        Ok((empty_github_work(), vec![]))
    }

    async fn request_binding(
        &self,
        session: &str,
        hash: &str,
        id: &str,
        members: &LegacyMembers,
        now: f64,
    ) -> Result<(), DataError> {
        let mut s = self.state.write().unwrap();
        let session = s
            .github_sessions
            .get(session)
            .filter(|x| x.expires_at > now)
            .ok_or(DataError::InvalidGitHubSession)?
            .clone();
        let uid = session.github_id;
        if s.github_legacy_deadline.is_some_and(|d| d <= now) {
            return Err(DataError::NotFound("legacy migration window closed".into()));
        }
        let (member, roles) = s.eligible(hash, members).ok_or_else(|| {
            DataError::NotFound("an active named non-admin member token is required".into())
        })?;
        if s.github_members.contains_key(&uid)
            || s.github_members
                .values()
                .any(|m| m.member_id.eq_ignore_ascii_case(&member))
        {
            return Err(DataError::Conflict("member already bound".into()));
        }
        s.github_requests.insert(uid, member.clone());
        let request = json!({
            "github_id":uid,"member_id":member,"login":session.login,
            "roles":json!(roles).to_string(),"request_id":id,"requested_at":now
        });
        s.pending.insert(uid, (hash.into(), request));
        s.audit(&uid.to_string(), "request", Some(uid), Some(member), now);
        Ok(())
    }

    async fn manage_github(
        &self,
        actor: &str,
        action: GitHubManagement,
        members: &LegacyMembers,
        now: f64,
    ) -> Result<serde_json::Value, DataError> {
        let mut s = self.state.write().unwrap();
        let missing = || DataError::NotFound("not found".into());
        match action {
            GitHubManagement::List => {}
            GitHubManagement::Start { session_hash } => {
                if !s
                    .github_sessions
                    .get(&session_hash)
                    .filter(|r| r.expires_at > now)
                    .and_then(|r| s.github_members.get(&r.github_id))
                    .is_some_and(|m| m.member_id == actor && m.roles.iter().any(|r| r == "admin"))
                {
                    return Err(DataError::InvalidGitHubSession);
                }
                s.github_legacy_deadline.get_or_insert(now + 30. * 86400.);
                s.audit(actor, "start_migration", None, None, now);
            }
            GitHubManagement::Review {
                uid,
                request_id,
                approve,
            } => {
                let (hash, row) = s
                    .pending
                    .get(&uid)
                    .filter(|(_, v)| v["request_id"] == request_id)
                    .ok_or_else(missing)?
                    .clone();
                let member = s.github_requests[&uid].clone();
                if approve {
                    let denied =
                        || DataError::NotFound("legacy credential no longer eligible".into());
                    let (name, roles) = s.eligible(&hash, members).ok_or_else(denied)?;
                    if s.github_legacy_deadline.is_some_and(|d| d <= now)
                        || member != name
                        || row["roles"]
                            .as_str()
                            .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
                            .as_ref()
                            != Some(&roles)
                    {
                        return Err(denied());
                    }
                    if s.github_members.contains_key(&uid)
                        || s.github_members
                            .values()
                            .any(|m| m.member_id.eq_ignore_ascii_case(&member))
                    {
                        return Err(DataError::Conflict("member already bound".into()));
                    }
                    s.github_members.insert(
                        uid,
                        GitHubMemberRecord {
                            github_id: uid,
                            login: row["login"].as_str().unwrap().into(),
                            member_id: name,
                            roles,
                            joined_at: now,
                            legacy_blocked: false,
                        },
                    );
                    s.github_requests
                        .retain(|_, m| !m.eq_ignore_ascii_case(&member));
                    s.pending.retain(|_, (_, v)| {
                        !v["member_id"]
                            .as_str()
                            .unwrap()
                            .eq_ignore_ascii_case(&member)
                    });
                }
                s.pending.remove(&uid);
                s.github_requests.remove(&uid);
                s.audit(
                    actor,
                    if approve { "bind" } else { "reject" },
                    Some(uid),
                    Some(member),
                    now,
                );
            }
            GitHubManagement::Membership { uid, roles } => {
                let m = s.github_members.get_mut(&uid).ok_or_else(missing)?;
                let remove = roles.is_none();
                m.roles = roles.unwrap_or_default();
                m.legacy_blocked = true;
                let member = m.member_id.clone();
                s.github_policy_enabled = true;
                if remove {
                    s.github_sessions.retain(|_, r| r.github_id != uid);
                }
                for d in s
                    .github_devices
                    .values()
                    .filter(|d| d.github_id == uid)
                    .cloned()
                    .collect::<Vec<_>>()
                {
                    release_github_device_replacement_mem(&mut s, uid, &d.name, &d.role);
                    s.github_devices.remove(&d.id);
                }
                for i in s
                    .prover_instances
                    .values_mut()
                    .filter(|i| i.member_id == member)
                {
                    i.session_hash = None;
                    i.issuer_hash = None;
                }
                s.audit(
                    actor,
                    if remove { "remove" } else { "roles" },
                    Some(uid),
                    Some(member),
                    now,
                );
            }
        }
        let mut legacy=s.tokens.values().map(|t|json!({
            "source":"invite","member_id":t.record.member_id,"token_hint":t.record.token_hint,
            "revoked_at":t.record.revoked_at,"last_used_at":t.record.last_used_at
        })).collect::<Vec<_>>();
        legacy.extend(members.values().map(|(name, _)| {
            json!({
                "source":"static","member_id":name,"token_hint":"static",
                "revoked_at":null,"last_used_at":null
            })
        }));
        let members = s
            .github_members
            .values()
            .map(|m| {
                json!({
                    "github_id":m.github_id,"login":m.login,"member_id":m.member_id,
                    "roles":json!(m.roles).to_string(),"joined_at":m.joined_at,
                    "legacy_blocked":i32::from(m.legacy_blocked)
                })
            })
            .collect::<Vec<_>>();
        Ok(json!({
            "deadline":s.github_legacy_deadline,"legacy":legacy,"members":members,
            "requests":s.pending.values().map(|(_,v)|v).collect::<Vec<_>>(),
            "audit":s.github_audit.iter().rev().take(50).collect::<Vec<_>>()
        }))
    }

    async fn set_maintenance(
        &self,
        enabled: bool,
        now: f64,
    ) -> Result<MaintenanceState, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        state.maintenance = MaintenanceState {
            enabled,
            updated_at: now,
        };
        Ok(state.maintenance.clone())
    }

    async fn prover_snapshot_raw(
        &self,
        member_id: &str,
        default_agent_id: &str,
        activity: bool,
        _now: f64,
    ) -> Result<ProverSnapshotRaw, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let instances = ensure_slots_mem(&mut state, member_id, default_agent_id);
        let prefix = format!("{member_id}:");
        let active_leases = state
            .active_leases
            .iter()
            .filter(|l| l.claimed_by == member_id || l.claimed_by.starts_with(&prefix))
            .cloned()
            .collect();
        let mut solved_last_hour = BTreeMap::new();
        if activity {
            for ((m, agent), &cnt) in &state.solved_last_hour {
                if m == member_id {
                    solved_last_hour.insert(agent.clone(), cnt);
                }
            }
        }
        Ok(ProverSnapshotRaw {
            goldbach_points: None,
            instances,
            active_leases,
            solved_last_hour,
        })
    }

    async fn prover_configure(
        &self,
        member_id: &str,
        cmd: &ProverConfigureCommand,
        default_agent_id: &str,
        new_agent_ids: &[String],
    ) -> Result<(), DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let rows = ensure_slots_mem(&mut state, member_id, default_agent_id);
        match cmd {
            ProverConfigureCommand::Count(count) => {
                let target = *count as usize;
                let enabled: Vec<i32> = rows.iter().filter(|r| r.enabled).map(|r| r.slot).collect();
                if enabled.len() > target {
                    for &slot in &enabled[target..] {
                        if let Some(r) = state
                            .prover_instances
                            .get_mut(&(member_id.to_string(), slot))
                        {
                            r.enabled = false;
                        }
                    }
                } else {
                    let need = target - enabled.len();
                    let disabled: Vec<i32> =
                        rows.iter().filter(|r| !r.enabled).map(|r| r.slot).collect();
                    for &slot in disabled.iter().take(need) {
                        if let Some(r) = state
                            .prover_instances
                            .get_mut(&(member_id.to_string(), slot))
                        {
                            r.enabled = true;
                        }
                    }
                    let mut id_iter = new_agent_ids.iter();
                    for slot in (rows.len() as i32 + 1)..=(*count) {
                        let agent_id = id_iter.next().ok_or_else(|| {
                            DataError::Query("insufficient pre-generated agent IDs".into())
                        })?;
                        state.prover_instances.insert(
                            (member_id.to_string(), slot),
                            ProverInstanceRow {
                                member_id: member_id.to_string(),
                                slot,
                                agent_id: agent_id.clone(),
                                enabled: true,
                                session_hash: None,
                                issuer_hash: None,
                                last_seen_at: None,
                            },
                        );
                    }
                }
            }
            ProverConfigureCommand::Stop(slots) => {
                let existing: BTreeSet<i32> = rows.iter().map(|r| r.slot).collect();
                if slots.iter().any(|s| !existing.contains(s)) {
                    return Err(DataError::NotFound("unknown slot".into()));
                }
                for &slot in slots {
                    if let Some(r) = state
                        .prover_instances
                        .get_mut(&(member_id.to_string(), slot))
                    {
                        r.enabled = false;
                    }
                }
            }
        }
        Ok(())
    }

    async fn prover_attach(
        &self,
        member_id: &str,
        issuer: ProverIssuer<'_>,
        slot: i32,
        default_agent_id: &str,
        new_session_hash: &str,
        now: f64,
    ) -> Result<String, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let issuer_hash = match issuer {
            ProverIssuer::Other(hash) => hash,
            ProverIssuer::Device(hash) => {
                if !state.github_devices.values().any(|d| {
                    d.token_hash == hash
                        && matches!(d.role.as_str(), "prover" | "planner")
                        && state
                            .github_members
                            .get(&d.github_id)
                            .is_some_and(|m| m.member_id == member_id)
                }) {
                    return Err(DataError::InvalidGitHubSession);
                }
                hash
            }
        };
        let rows = ensure_slots_mem(&mut state, member_id, default_agent_id);
        let row = rows
            .into_iter()
            .find(|r| r.slot == slot)
            .ok_or_else(|| DataError::Conflict("slot is not enabled".into()))?;
        if !row.enabled {
            return Err(DataError::Conflict("slot is not enabled".into()));
        }
        if row.session_hash.is_some()
            && row
                .last_seen_at
                .is_some_and(|seen| seen > now - PROVER_HEARTBEAT_TTL_SECS)
        {
            return Err(DataError::Conflict(
                "slot already has a connected Prover".into(),
            ));
        }
        release_agent_mem(&mut state, &row.agent_id);
        if let Some(r) = state
            .prover_instances
            .get_mut(&(member_id.to_string(), slot))
        {
            r.session_hash = Some(new_session_hash.to_string());
            r.issuer_hash = Some(issuer_hash.to_string());
            r.last_seen_at = Some(now);
        }
        Ok(row.agent_id)
    }

    async fn prover_session_hash(
        &self,
        member_id: &str,
        agent_id: &str,
    ) -> Result<Option<Option<String>>, DataError> {
        let state = self.state.read().expect("mock account lock");
        Ok(state
            .prover_instances
            .values()
            .find(|r| r.member_id == member_id && r.agent_id == agent_id)
            .map(|r| r.session_hash.clone()))
    }

    async fn prover_revoke(
        &self,
        member_id: &str,
        agent_id: &str,
        expected_session_hash: &str,
        _now: f64,
    ) -> Result<(), DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let key = state
            .prover_instances
            .iter()
            .find(|(_, r)| r.member_id == member_id && r.agent_id == agent_id)
            .map(|(k, _)| k.clone())
            .ok_or_else(|| DataError::NotFound(agent_id.to_string()))?;
        let current = state.prover_instances[&key].session_hash.as_deref();
        if current != Some(expected_session_hash) {
            return Err(DataError::Conflict("节点会话已变化，请刷新后重试".into()));
        }
        release_agent_mem(&mut state, agent_id);
        if let Some(r) = state.prover_instances.get_mut(&key) {
            r.enabled = false;
            r.session_hash = None;
            r.issuer_hash = None;
        }
        Ok(())
    }

    async fn prover_pulse(
        &self,
        session_hash: &str,
        disconnect: bool,
        now: f64,
    ) -> Result<ProverPulseResult, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let key = state
            .prover_instances
            .iter()
            .find(|(_, r)| {
                r.session_hash.as_deref() == Some(session_hash)
                    && r.last_seen_at
                        .is_some_and(|seen| seen > now - PROVER_HEARTBEAT_TTL_SECS)
            })
            .map(|(k, _)| k.clone())
            .ok_or_else(|| DataError::NotFound("Prover session expired".into()))?;
        let (enabled, agent_id) = {
            let r = state.prover_instances.get_mut(&key).unwrap();
            r.last_seen_at = Some(now);
            (r.enabled, r.agent_id.clone())
        };
        let held = state
            .active_leases
            .iter()
            .find(|l| l.claimed_by == agent_id)
            .map(|l| l.node_id.clone());
        let stop = disconnect || (!enabled && held.is_none());
        if stop {
            release_agent_mem(&mut state, &agent_id);
            if let Some(r) = state.prover_instances.get_mut(&key) {
                r.session_hash = None;
                r.issuer_hash = None;
            }
        }
        Ok(ProverPulseResult {
            agent_id,
            broadcasts: None,
            stop,
            enabled,
            node_id: if stop { None } else { held },
        })
    }

    async fn create_invite(&self, params: &InsertInviteParams) -> Result<InviteRecord, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let record = InviteRecord {
            invite_id: params.invite_id.clone(),
            code_hint: params.code_hint.clone(),
            role: params.role.clone(),
            roles: params.roles.clone(),
            max_uses: params.max_uses,
            uses_count: 0,
            expires_at: params.expires_at,
            created_by: params.created_by.clone(),
            created_at: params.created_at,
            revoked_at: None,
            note: params.note.clone(),
            active: params.expires_at.is_none_or(|e| e > params.created_at),
        };
        state.invites.insert(
            params.invite_id.clone(),
            MockInviteRow {
                record: record.clone(),
                code_hash: params.code_hash.clone(),
            },
        );
        Ok(record)
    }

    async fn list_invites(&self, now: f64) -> Result<Vec<InviteRecord>, DataError> {
        let state = self.state.read().expect("mock account lock");
        let mut out: Vec<InviteRecord> = state
            .invites
            .values()
            .map(|row| {
                let mut r = row.record.clone();
                r.active = r.revoked_at.is_none()
                    && r.uses_count < r.max_uses
                    && r.expires_at.is_none_or(|e| e > now);
                r
            })
            .collect();
        out.sort_by(|a, b| {
            b.created_at
                .total_cmp(&a.created_at)
                .then_with(|| a.invite_id.cmp(&b.invite_id))
        });
        Ok(out)
    }

    async fn revoke_invite(&self, invite_id: &str, now: f64) -> Result<InviteRecord, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let row = state
            .invites
            .get_mut(invite_id)
            .ok_or_else(|| DataError::NotFound(invite_id.to_string()))?;
        if row.record.revoked_at.is_none() {
            row.record.revoked_at = Some(now);
        }
        row.record.active = false;
        Ok(row.record.clone())
    }

    async fn redeem_invite(
        &self,
        params: &RedeemInviteDbParams,
    ) -> Result<RedeemInviteDbResult, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        if state.github_legacy_deadline.is_some() {
            return Err(DataError::Conflict(
                "use GitHub login to redeem this invitation".into(),
            ));
        }
        let invite_id = state
            .invites
            .iter()
            .find(|(_, row)| {
                row.code_hash == params.code_hash
                    && row.record.revoked_at.is_none()
                    && row.record.expires_at.is_none_or(|e| e > params.now)
                    && row.record.uses_count < row.record.max_uses
            })
            .map(|(id, _)| id.clone())
            .ok_or_else(|| {
                DataError::NotFound("invalid, expired, or exhausted invite code".into())
            })?;
        let invite_role = state.invites[&invite_id].record.role.clone();
        let invite_roles = state.invites[&invite_id].record.roles.clone();
        if !matches!(invite_role.as_str(), "prover" | "planner")
            || invite_roles != vec![invite_role.clone()]
        {
            return Err(DataError::Conflict(
                "invite role is no longer available".into(),
            ));
        }
        let (issued_role, issued_roles) =
            resolve_redeemed_roles(&invite_role, params.requested_roles.as_deref())
                .map_err(|e| DataError::Conflict(e.to_string()))?;
        let taken = params
            .reserved_members
            .iter()
            .any(|m| m.eq_ignore_ascii_case(&params.member_id))
            || state
                .tokens
                .values()
                .any(|t| t.record.member_id.eq_ignore_ascii_case(&params.member_id))
            || state
                .existing_github_members
                .iter()
                .any(|m| m.eq_ignore_ascii_case(&params.member_id))
            || state
                .existing_task_planners
                .iter()
                .any(|m| m.eq_ignore_ascii_case(&params.member_id));
        if taken {
            return Err(DataError::Conflict(
                "member_id is already registered".into(),
            ));
        }
        if let Some(inv) = state.invites.get_mut(&invite_id) {
            inv.record.uses_count += 1;
        }
        state.tokens.insert(
            params.token_id.clone(),
            MockTokenRow {
                record: AdminMemberTokenRecord {
                    token_id: Some(params.token_id.clone()),
                    token_hint: params.token_hint.clone(),
                    member_id: params.member_id.clone(),
                    role: issued_role.clone(),
                    roles: issued_roles.clone(),
                    invite_id: Some(invite_id.clone()),
                    created_at: Some(params.now),
                    revoked_at: None,
                    last_used_at: None,
                    active: true,
                    source: "dynamic".into(),
                },
                token_hash: params.token_hash.clone(),
            },
        );
        Ok(RedeemInviteDbResult {
            token_id: params.token_id.clone(),
            token_hint: params.token_hint.clone(),
            member_id: params.member_id.clone(),
            role: issued_role,
            roles: issued_roles,
            invite_id,
        })
    }

    async fn list_member_tokens(
        &self,
        _now: f64,
    ) -> Result<Vec<AdminMemberTokenRecord>, DataError> {
        let state = self.state.read().expect("mock account lock");
        let mut out: Vec<AdminMemberTokenRecord> =
            state.tokens.values().map(|t| t.record.clone()).collect();
        out.sort_by(|a, b| {
            b.created_at
                .unwrap_or(0.0)
                .total_cmp(&a.created_at.unwrap_or(0.0))
                .then_with(|| a.token_id.cmp(&b.token_id))
        });
        Ok(out)
    }

    async fn get_member_token(
        &self,
        token_id: &str,
        _now: f64,
    ) -> Result<Option<AdminMemberTokenRecord>, DataError> {
        let state = self.state.read().expect("mock account lock");
        Ok(state.tokens.get(token_id).map(|t| t.record.clone()))
    }

    async fn revoke_member_token(
        &self,
        token_id: &str,
        now: f64,
    ) -> Result<AdminMemberTokenRecord, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let record = {
            let row = state
                .tokens
                .get_mut(token_id)
                .ok_or_else(|| DataError::NotFound(token_id.to_string()))?;
            if row.record.revoked_at.is_none() {
                row.record.revoked_at = Some(now);
            }
            row.record.active = false;
            row.record.clone()
        };
        for inst in state.prover_instances.values_mut() {
            if inst.member_id == record.member_id {
                inst.session_hash = None;
                inst.issuer_hash = None;
            }
        }
        let agent_prefix = format!("{}:", record.member_id);
        state.active_leases.retain(|lease| {
            lease.claimed_by != record.member_id && !lease.claimed_by.starts_with(&agent_prefix)
        });
        Ok(record)
    }

    async fn set_member_token_trusted(
        &self,
        token_id: &str,
        trusted: bool,
        _now: f64,
    ) -> Result<AdminMemberTokenRecord, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let record = {
            let row = state
                .tokens
                .get_mut(token_id)
                .ok_or_else(|| DataError::NotFound(token_id.to_string()))?;
            if row.record.revoked_at.is_some() {
                return Err(DataError::Conflict(
                    "cannot change trust of a revoked token".into(),
                ));
            }
            if !row.record.roles.iter().any(|r| is_verifier_role(r)) {
                return Err(DataError::Conflict(
                    "token does not include a verifier role".into(),
                ));
            }
            let target = if trusted {
                "trusted_verifier"
            } else {
                "draft_verifier"
            };
            let mapped: Vec<String> = row
                .record
                .roles
                .iter()
                .map(|r| {
                    if is_verifier_role(r) {
                        target.to_string()
                    } else {
                        r.clone()
                    }
                })
                .collect();
            let (new_role, updated_roles) = validate_member_roles(&mapped, None)
                .map_err(|e| DataError::Conflict(e.to_string()))?;
            row.record.role = new_role;
            row.record.roles = updated_roles;
            row.record.clone()
        };
        state
            .worker_trusted
            .insert(record.member_id.clone(), trusted);
        Ok(record)
    }

    async fn promote_github_verifier(
        &self,
        actor: &str,
        input: &PromoteGitHubVerifier,
        now: f64,
    ) -> Result<u64, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let member = state
            .github_members
            .get_mut(&input.github_id)
            .filter(|member| member.member_id == input.member_id)
            .ok_or_else(|| DataError::NotFound("GitHub membership".into()))?;
        member.roles = input
            .promoted_roles(&member.roles)
            .map_err(|err| DataError::Conflict(err.to_string()))?;
        let mut promoted = 0;
        for device in state.github_devices.values_mut() {
            if device.github_id == input.github_id && device.role == "draft_verifier" {
                device.role = "trusted_verifier".into();
                promoted += 1;
            }
        }
        let id = state.github_audit.len() as i64 + 1;
        state.github_audit.push(GitHubAuditEntry {
            id,
            actor: actor.into(),
            action: "promote_verifier".into(),
            github_id: Some(input.github_id),
            member_id: Some(input.member_id.clone()),
            at: now,
        });
        Ok(promoted)
    }

    async fn create_github_flow(
        &self,
        state_hash: &str,
        verifier: &str,
        now: f64,
        expires_at: f64,
    ) -> Result<(), DataError> {
        let mut state = self.state.write().expect("mock account lock");
        state.github_flows.retain(|_, (_, exp)| *exp > now);
        state
            .github_flows
            .insert(state_hash.to_string(), (verifier.to_string(), expires_at));
        Ok(())
    }

    async fn consume_github_flow(
        &self,
        state_hash: &str,
        now: f64,
    ) -> Result<Option<String>, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        Ok(state
            .github_flows
            .remove(state_hash)
            .filter(|(_, exp)| *exp > now)
            .map(|(v, _)| v))
    }

    async fn create_github_session(
        &self,
        session_hash: &str,
        github_id: i64,
        login: &str,
        now: f64,
        expires_at: f64,
    ) -> Result<(), DataError> {
        let mut state = self.state.write().expect("mock account lock");
        state.github_sessions.retain(|_, s| s.expires_at > now);
        state.github_sessions.insert(
            session_hash.to_string(),
            MockGitHubSessionRow {
                session_hash: session_hash.to_string(),
                github_id,
                login: login.to_string(),
                expires_at,
            },
        );
        state
            .github_member_logins
            .insert(github_id, login.to_string());
        Ok(())
    }

    async fn activate_github_devices(
        &self,
        session_hash: &str,
        member: &GitHubMemberRecord,
        devices: &[DeviceEnrollment],
        now: f64,
    ) -> Result<(), DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let uid = member.github_id;
        let grants = available_roles(&member.roles);
        if !state
            .github_sessions
            .get(session_hash)
            .is_some_and(|s| s.github_id == uid && s.expires_at > now)
            || !state
                .github_members
                .get(&uid)
                .is_some_and(|m| m.member_id == member.member_id && m.roles == member.roles)
            || devices.is_empty()
            || devices.iter().any(|d| !grants.contains(&d.role))
        {
            return Err(DataError::InvalidGitHubSession);
        }
        state.github_sessions.remove(session_hash);
        for device in devices {
            if let Some(other) = device.opposite_verifier() {
                release_github_device_replacement_mem(&mut state, uid, &device.name, other);
                state.github_devices.retain(|_, d| {
                    !(d.github_id == uid && d.name == device.name && d.role == other)
                });
            }
            release_github_device_replacement_mem(&mut state, uid, &device.name, &device.role);
            create_github_device_mem(
                &mut state,
                uid,
                &device.name,
                &device.role,
                &device.token_hash,
            );
            let id = state.github_audit.len() as i64 + 1;
            state.github_audit.push(GitHubAuditEntry {
                id,
                actor: member.member_id.clone(),
                action: "authorize_device".into(),
                github_id: Some(uid),
                member_id: Some(member.member_id.clone()),
                at: now,
            });
        }
        Ok(())
    }

    async fn delete_github_session(&self, session_hash: &str) -> Result<bool, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        Ok(state.github_sessions.remove(session_hash).is_some())
    }

    async fn list_github_devices(
        &self,
        github_id: i64,
    ) -> Result<Vec<GitHubDeviceSummary>, DataError> {
        let state = self.state.read().expect("mock account lock");
        Ok(state
            .github_devices
            .values()
            .filter(|d| d.github_id == github_id)
            .map(|d| GitHubDeviceSummary {
                id: d.id,
                name: d.name.clone(),
                role: d.role.clone(),
            })
            .collect())
    }

    async fn create_github_device(
        &self,
        github_id: i64,
        name: &str,
        role: &str,
        token_hash: &str,
    ) -> Result<(), DataError> {
        let mut state = self.state.write().expect("mock account lock");
        create_github_device_mem(&mut state, github_id, name, role, token_hash);
        Ok(())
    }

    async fn revoke_github_device(
        &self,
        session: Option<&str>,
        github_id: i64,
        device_id: i64,
        actor: &str,
        member_id: &str,
        now: f64,
    ) -> Result<(), DataError> {
        let mut state = self.state.write().expect("mock account lock");
        if let Some(hash) = session {
            if !state
                .github_sessions
                .get(hash)
                .is_some_and(|s| s.github_id == github_id && s.expires_at > now)
                || !state
                    .github_members
                    .get(&github_id)
                    .is_some_and(|m| m.member_id == member_id && !m.roles.is_empty())
            {
                return Err(DataError::InvalidGitHubSession);
            }
        }
        let dev = state
            .github_devices
            .get(&device_id)
            .filter(|d| d.github_id == github_id)
            .cloned()
            .ok_or_else(|| DataError::NotFound(device_id.to_string()))?;
        state.github_devices.remove(&device_id);
        let agents: Vec<String> = state
            .prover_instances
            .values()
            .filter(|i| i.issuer_hash.as_deref() == Some(dev.token_hash.as_str()))
            .map(|i| i.agent_id.clone())
            .collect();
        for a in agents {
            release_agent_mem(&mut state, &a);
        }
        for inst in state.prover_instances.values_mut() {
            if inst.issuer_hash.as_deref() == Some(dev.token_hash.as_str()) {
                inst.session_hash = None;
                inst.issuer_hash = None;
            }
        }
        let id = (state.github_audit.len() + 1) as i64;
        state.github_audit.push(GitHubAuditEntry {
            id,
            actor: actor.to_string(),
            action: "revoke_device".into(),
            github_id: Some(github_id),
            member_id: Some(member_id.to_string()),
            at: now,
        });
        Ok(())
    }

    async fn record_github_audit(
        &self,
        actor: &str,
        action: &str,
        github_id: Option<i64>,
        member_id: Option<&str>,
        now: f64,
    ) -> Result<(), DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let id = (state.github_audit.len() + 1) as i64;
        state.github_audit.push(GitHubAuditEntry {
            id,
            actor: actor.to_string(),
            action: action.to_string(),
            github_id,
            member_id: member_id.map(String::from),
            at: now,
        });
        Ok(())
    }

    async fn delete_github_device(
        &self,
        github_id: i64,
        name: &str,
        role: &str,
    ) -> Result<bool, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let existing = state
            .github_devices
            .iter()
            .find(|(_, d)| d.github_id == github_id && d.name == name && d.role == role)
            .map(|(id, _)| *id);
        match existing {
            Some(id) => {
                state.github_devices.remove(&id);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn release_github_device_replacement(
        &self,
        github_id: i64,
        name: &str,
        role: &str,
        _now: f64,
    ) -> Result<(), DataError> {
        let mut state = self.state.write().expect("mock account lock");
        release_github_device_replacement_mem(&mut state, github_id, name, role);
        Ok(())
    }

    async fn github_request_member(&self, github_id: i64) -> Result<Option<String>, DataError> {
        let state = self.state.read().expect("mock account lock");
        Ok(state.github_requests.get(&github_id).cloned())
    }

    async fn publish_global_notice(
        &self,
        params: &PublishNoticeDbParams,
    ) -> Result<SiteNoticeRecord, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let existing = state
            .notices
            .iter()
            .find(|n| {
                n.record.publisher == params.publisher && n.record.request_key == params.request_key
            })
            .map(|n| n.record.clone());
        let start = params
            .starts_at
            .unwrap_or_else(|| existing.as_ref().map_or(params.now, |r| r.created_at));
        let deadline = if params.action == "pause" && params.deadline.is_none() {
            Some(match params.expires_at {
                Some(exp) => (start + 300.0).min(exp),
                None => start + 300.0,
            })
        } else {
            params.deadline
        };
        if let Some(prev) = existing {
            let same = prev.audience == params.audience
                && prev.level == params.level
                && prev.public == params.public
                && prev.body == params.body
                && prev.action == params.action
                && prev.task_id == params.task_id
                && prev.starts_at == start
                && prev.expires_at == params.expires_at
                && prev.deadline == deadline;
            if !same {
                return Err(DataError::Conflict(
                    "request_key already used for another notice".into(),
                ));
            }
            return Ok(prev);
        }
        if params.expires_at.is_some_and(|exp| exp <= start)
            || deadline.is_some_and(|dl| {
                !matches!(params.action.as_str(), "pause" | "focus")
                    || dl < start
                    || params.expires_at.is_some_and(|exp| dl > exp)
            })
        {
            return Err(DataError::Conflict("invalid notice time window".into()));
        }
        state.next_notice_id += 1;
        let record = SiteNoticeRecord {
            id: state.next_notice_id,
            publisher: params.publisher.clone(),
            request_key: params.request_key.clone(),
            audience: params.audience.clone(),
            body: params.body.clone(),
            level: params.level.clone(),
            public: params.public,
            action: params.action.clone(),
            task_id: params.task_id.clone(),
            created_at: params.now,
            starts_at: start,
            expires_at: params.expires_at,
            deadline,
        };
        state.notices.push(MockNoticeRow {
            record: record.clone(),
            revoked_at: None,
            revoked_by: None,
        });
        Ok(record)
    }

    async fn revoke_global_notice(
        &self,
        notice_id: i64,
        publisher: &str,
        now: f64,
    ) -> Result<i64, DataError> {
        let mut state = self.state.write().expect("mock account lock");
        let row = state
            .notices
            .iter_mut()
            .find(|n| n.record.id == notice_id)
            .ok_or_else(|| DataError::NotFound(notice_id.to_string()))?;
        if row.record.action != "inform" {
            return Err(DataError::Conflict(
                "publish a normal generation to resume dispatch".into(),
            ));
        }
        if row.revoked_at.is_none() {
            row.revoked_at = Some(now);
            row.revoked_by = Some(publisher.to_string());
        }
        Ok(notice_id)
    }
}

/// Read-side credential resolution for device-flow service tests: sessions,
/// devices, members and member tokens backed by the same in-memory state.
#[async_trait]
impl AuthRepository for MockAccountRepo {
    async fn member_token(&self, token_hash: &str) -> Result<Option<MemberTokenRecord>, DataError> {
        let state = self.state.read().expect("mock account lock");
        Ok(state.tokens.get(token_hash).map(|row| MemberTokenRecord {
            token_id: row.record.token_id.clone().unwrap_or_default(),
            member_id: row.record.member_id.clone(),
            role: row.record.role.clone(),
            roles: row.record.roles.clone(),
            created_at: row.record.created_at.unwrap_or_default(),
            last_used_at: row.record.last_used_at,
        }))
    }

    async fn github_policy(&self) -> Result<GitHubPolicyRecord, DataError> {
        let state = self.state.read().expect("mock account lock");
        Ok(GitHubPolicyRecord {
            enforced: state.github_policy_enabled || state.github_legacy_deadline.is_some(),
            legacy_deadline: state.github_legacy_deadline,
        })
    }

    async fn github_member(
        &self,
        member_id: &str,
    ) -> Result<Option<GitHubMemberRecord>, DataError> {
        let state = self.state.read().expect("mock account lock");
        Ok(state
            .github_members
            .values()
            .find(|m| m.member_id.to_lowercase() == member_id.to_lowercase())
            .cloned())
    }

    async fn github_session(
        &self,
        session_hash: &str,
        now: f64,
    ) -> Result<Option<GitHubSessionRecord>, DataError> {
        let state = self.state.read().expect("mock account lock");
        Ok(state
            .github_sessions
            .get(session_hash)
            .filter(|row| row.expires_at > now)
            .map(|row| GitHubSessionRecord {
                github_id: row.github_id,
                login: row.login.clone(),
                expires_at: row.expires_at,
                member: state.github_members.get(&row.github_id).cloned(),
            }))
    }

    async fn github_device(
        &self,
        token_hash: &str,
    ) -> Result<Option<GitHubDeviceRecord>, DataError> {
        let state = self.state.read().expect("mock account lock");
        Ok(state
            .github_devices
            .values()
            .find(|d| d.token_hash == token_hash)
            .map(|d| GitHubDeviceRecord {
                id: d.id,
                github_id: d.github_id,
                name: d.name.clone(),
                role: d.role.clone(),
                member: state.github_members.get(&d.github_id).cloned(),
            }))
    }

    async fn prover_instance(
        &self,
        session_hash: &str,
    ) -> Result<Option<ProverInstanceRecord>, DataError> {
        let state = self.state.read().expect("mock account lock");
        Ok(state
            .prover_instances
            .values()
            .find(|i| i.session_hash.as_deref() == Some(session_hash))
            .map(|i| ProverInstanceRecord {
                member_id: i.member_id.clone(),
                slot: i.slot,
                agent_id: i.agent_id.clone(),
                enabled: i.enabled,
                issuer_hash: i.issuer_hash.clone(),
                last_seen_at: i.last_seen_at,
            }))
    }
}

impl MockAccountState {
    fn eligible(&self, hash: &str, members: &LegacyMembers) -> Option<(String, Vec<String>)> {
        let (name, roles) = members.get(hash).cloned().or_else(|| {
            self.tokens
                .values()
                .find(|t| t.token_hash == hash && t.record.revoked_at.is_none())
                .map(|t| (t.record.member_id.clone(), t.record.roles.clone()))
        })?;
        if name.is_empty() {
            return None;
        }
        Some((name, migration_roles(&roles)?))
    }
    fn audit(
        &mut self,
        actor: &str,
        action: &str,
        github_id: Option<i64>,
        member_id: Option<String>,
        at: f64,
    ) {
        self.github_audit.push(GitHubAuditEntry {
            id: self.github_audit.len() as i64 + 1,
            actor: actor.into(),
            action: action.into(),
            github_id,
            member_id,
            at,
        });
    }
}
