//! One capacity projection for MCP, HTTP and quota errors.
use super::*;

impl<R: NodeWriteRepository + McpProverRepository> McpService<R> {
    fn quota_fields(&self, q: &pm_domain::ProofQuota) -> Value {
        let occupied = q.locked && !q.released;
        let can_release = self.config.release_after_submit && occupied && q.acknowledged && q.owner;
        let hint = if !q.locked {
            "本次作业不再锁定节点，也不占用名额。"
        } else if !q.acknowledged {
            "外部受理尚未确认，请先用 get_verification_job 对账。"
        } else if q.released {
            "个人名额和实例槽位已归还，节点仍在等待 Lean 验证。"
        } else if can_release {
            "正式证明已受理。可保留名额等待，或用 manage_lease(action=release_after_submit, job_id) 提前归还个人名额和实例槽位。节点保持锁定，贡献归原提交者。"
        } else {
            "正式证明已受理，节点锁定并占用名额，请等待服务端结算。"
        };
        json!({
            "job_id":q.job_id, "node_id":q.node_id,
            "verifier_accepted":q.acknowledged, "verification_locked":q.locked,
            "quota_occupied":occupied, "quota_released_early":q.released,
            "can_release_after_submit":can_release,
            "release_action":can_release.then(|| json!({"tool":"manage_lease","arguments":{
                "action":"release_after_submit","job_id":q.job_id}})),
            "hint":hint
        })
    }

    pub(super) async fn with_proof_quota(
        &self,
        session: &McpSession,
        mut payload: Value,
    ) -> Result<Value, NativeToolError> {
        if payload["operation"] != "submit_proof" {
            return Ok(payload);
        }
        let Some(id) = payload["job_id"].as_str() else {
            return Ok(payload);
        };
        let quota = self
            .repo
            .proof_quota(
                session.auth.member_id.as_deref(),
                session.auth.agent_id.as_deref(),
                session.instance_session.as_deref(),
                Some(id),
            )
            .await
            .map_err(DataError::into_domain)?
            .pop();
        if let Some(q) = quota {
            if let (Some(obj), Value::Object(fields)) =
                (payload.as_object_mut(), self.quota_fields(&q))
            {
                obj.extend(fields);
            }
        }
        Ok(payload)
    }

    pub(super) async fn verifying_jobs(
        &self,
        session: &McpSession,
    ) -> Result<Vec<Value>, NativeToolError> {
        let Some(member) = session.auth.member_id.as_deref() else {
            return Ok(vec![]);
        };
        let jobs = self
            .repo
            .proof_quota(
                Some(member),
                session.auth.agent_id.as_deref(),
                session.instance_session.as_deref(),
                None,
            )
            .await
            .map_err(DataError::into_domain)?;
        Ok(jobs.iter().map(|q| self.quota_fields(q)).collect())
    }

    pub(super) async fn handle_release_after_submit(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        if !self.config.release_after_submit {
            return Err(DomainError::Conflict("release_after_submit is disabled".into()).into());
        }
        let id = required_str(args, "job_id")?;
        let member =
            session.auth.member_id.as_deref().ok_or_else(|| {
                NativeToolError::Rpc(-32003, "authenticated member required".into())
            })?;
        let agent = if session.auth.agent_id.is_some() || args.get("agent_id").is_some() {
            Some(resolve_agent_id(session, args)?)
        } else {
            None
        };
        let job = self
            .repo
            .get_verification_job(id, now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound("verification job not found".into()))?;
        authorize_verification_job(session, &job)?;
        let q = self
            .repo
            .release_after_submit(
                member,
                agent.as_deref(),
                session.instance_session.as_deref(),
                id,
                now,
            )
            .await
            .map_err(|err| match err {
                DataError::Forbidden(msg) => NativeToolError::Rpc(-32003, msg),
                other => NativeToolError::Domain(other.into_domain()),
            })?;
        Ok(self.quota_fields(&q))
    }
}
