use pm_data::{AccountAdminRepository, DataError};
use pm_domain::*;

// ---------------------------------------------------------------------------
// 5. Admin controls service (maintenance, notices, runtime_settings CAS)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct AdminControlService<R> {
    repo: R,
}

impl<R: AccountAdminRepository> AdminControlService<R> {
    pub fn new(repo: R) -> Self {
        Self { repo }
    }

    pub async fn promote_github_verifier(
        &self,
        actor: &str,
        input: &PromoteGitHubVerifier,
        now: f64,
    ) -> Result<u64, DomainError> {
        if input.github_id <= 0 || input.member_id.is_empty() {
            return Err(DomainError::BadRequest("invalid GitHub membership".into()));
        }
        self.repo
            .promote_github_verifier(actor, input, now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn set_maintenance(
        &self,
        enabled: bool,
        now: f64,
    ) -> Result<MaintenanceState, DomainError> {
        self.repo
            .set_maintenance(enabled, now)
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn maintenance_enabled(&self) -> Result<bool, DomainError> {
        self.repo
            .maintenance_enabled()
            .await
            .map_err(DataError::into_domain)
    }

    pub async fn publish_notice(
        &self,
        input: PublishNoticeInput,
        now: f64,
    ) -> Result<SiteNoticeRecord, DomainError> {
        if input.request_key.is_empty() || input.request_key.chars().count() > 128 {
            return Err(DomainError::BadRequest(
                "expected request_key of 1–128 characters".into(),
            ));
        }
        if input.body.trim().is_empty() || input.body.chars().count() > 4096 {
            return Err(DomainError::BadRequest(
                "expected notice text of 1–4096 characters".into(),
            ));
        }
        if [&input.request_key, &input.body]
            .into_iter()
            .map(String::as_str)
            .chain(input.task_id.as_deref())
            .any(contains_proofmesh_secret)
        {
            return Err(DomainError::BadRequest(
                "submitted data contains a ProofMesh credential".into(),
            ));
        }
        if !matches!(input.audience.as_str(), "human" | "agent")
            || !matches!(input.level.as_str(), "info" | "warning" | "critical")
        {
            return Err(DomainError::BadRequest("unknown audience or level".into()));
        }
        if input.public && input.audience != "human" {
            return Err(DomainError::BadRequest(
                "only human notices may be public".into(),
            ));
        }
        if !matches!(
            input.action.as_str(),
            "inform" | "normal" | "pause" | "focus"
        ) || (input.action != "inform" && input.audience != "agent")
        {
            return Err(DomainError::BadRequest("invalid scheduling action".into()));
        }
        if input.task_id.is_some() != (input.action == "focus") {
            return Err(DomainError::BadRequest(
                "focus requires a target task".into(),
            ));
        }
        for stamp in [input.starts_at, input.expires_at, input.deadline]
            .into_iter()
            .flatten()
        {
            if !stamp.is_finite() || !(-1e15..1e15).contains(&stamp) {
                return Err(DomainError::BadRequest("expected finite Unix time".into()));
            }
        }
        let params = PublishNoticeDbParams {
            publisher: input.publisher,
            request_key: input.request_key,
            body: input.body,
            audience: input.audience,
            level: input.level,
            public: input.public,
            action: input.action,
            task_id: input.task_id,
            starts_at: input.starts_at,
            expires_at: input.expires_at,
            deadline: input.deadline,
            now,
        };
        self.repo
            .publish_global_notice(&params)
            .await
            .map_err(|e| match e {
                DataError::Conflict(msg) if msg == "invalid notice time window" => {
                    DomainError::BadRequest(msg)
                }
                other => other.into_domain(),
            })
    }

    pub async fn revoke_notice(
        &self,
        notice_id: i64,
        publisher: &str,
        now: f64,
    ) -> Result<i64, DomainError> {
        if notice_id <= 0 {
            return Err(DomainError::BadRequest("invalid notice ID".into()));
        }
        self.repo
            .revoke_global_notice(notice_id, publisher, now)
            .await
            .map_err(|e| match e {
                DataError::Conflict(msg)
                    if msg == "publish a normal generation to resume dispatch" =>
                {
                    DomainError::BadRequest(msg)
                }
                other => other.into_domain(),
            })
    }
}
