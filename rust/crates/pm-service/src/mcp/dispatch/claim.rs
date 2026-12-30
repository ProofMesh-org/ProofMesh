use super::super::*;

impl<R: NodeWriteRepository + McpProverRepository> McpService<R> {
    /// A secondary read may be unavailable after a successful lease commit.
    /// Never report the claim itself as failed or change dispatch eligibility.
    async fn annotate_work(
        &self,
        session: &McpSession,
        task_id: &str,
        rows: &mut [Value],
    ) -> Option<Value> {
        if rows.is_empty() {
            return None;
        }
        let (_, usage) = tokio::join!(
            self.annotate_handoffs(session, rows),
            tokio::time::timeout(
                std::time::Duration::from_millis(250),
                self.repo.lean_fragment_usage(task_id)
            ),
        );
        let (bytes, mode) = usage.ok()?.ok()??;
        Some(capacity::submission_capacity(bytes, &mode))
    }

    async fn annotate_claim(&self, session: &McpSession, task_id: &str, reply: &mut Value) {
        annotate_empty_checkpoint(reply);
        if let Some(hint) = self
            .annotate_work(session, task_id, std::slice::from_mut(reply))
            .await
        {
            reply["submission_capacity"] = hint;
        }
    }

    pub(super) async fn handle_claim_node(
        &self,
        session: &McpSession,
        target: &str,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        if target != "claim_node" {
            if !self.config.lease_preemption_enabled {
                return Err(DomainError::Conflict(
                    "lease preemption is disabled by Host configuration".into(),
                )
                .into());
            }
            if !session.auth.roles.contains("prover") || session.auth.member_id.is_none() {
                return Err(DomainError::Forbidden(
                    "authenticated Prover member required for lease preemption".into(),
                )
                .into());
            }
        }
        let node_id = required_str(args, "node_id")?;
        let agent_id = resolve_agent_id(session, args)?;
        let member_key = session
            .auth
            .member_id
            .clone()
            .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
        let is_planner = target == "claim_node" && session.auth.planner() && !session.is_instance();
        let force_takeover = optional_bool(args, "force_takeover")?.unwrap_or(false);
        if force_takeover && !is_planner {
            return Err(NativeToolError::Domain(DomainError::Forbidden(
                "planner role required for force_takeover".into(),
            )));
        }
        let custom_ttl = optional_positive_f64(args, "lease_ttl_seconds")?;
        let lease_ttl_seconds = if is_planner {
            custom_ttl.unwrap_or(PLANNER_DEFAULT_LEASE_TTL_SECONDS)
        } else {
            self.config.default_lease_ttl_seconds
        };
        let initial_activity_ttl_seconds = if is_planner {
            lease_ttl_seconds
        } else {
            self.config.initial_activity_ttl_seconds
        };
        let model = optional_present_str(args, "model_id")?.unwrap_or("unknown");
        let (available_minutes, max_verify_attempts) = bounds::claim_budgets(args)?;
        let tier_snapshot = self.config.model_tiers.snapshot();
        let allowed_tiers = self.config.model_tiers.eligible_minima_for_snapshot(
            &session.auth,
            model,
            &tier_snapshot,
        )?;
        let (model_family, harness, harness_version) = bounds::claim_attribution_fields(args)?;
        let max_active_leases_per_member =
            self.config.active_lease_limit(session, &member_key).await;
        let req = ClaimNodeRequest {
            node_id: node_id.to_string(),
            agent_id,
            member_key,
            model_id: model.into(),
            allowed_tiers,
            model_family,
            harness,
            harness_version,
            available_minutes,
            max_verify_attempts,
            lease_ttl_seconds,
            initial_activity_ttl_seconds,
            now,
            force_takeover,
            planner_override: is_planner,
            max_active_leases_per_member,
        };
        let eligible = |receipt: &pm_domain::SkeletonHoleReceipt| {
            crate::dispatch::eligible_holes(receipt, &tier_snapshot.config).any(|id| id == node_id)
        };
        let lease = match target {
            "request_preemption" => {
                let request = RequestPreemption {
                    claim: req,
                    hold_threshold_seconds: self.config.lease_preemption_hold_threshold_seconds,
                    grace_seconds: self.config.lease_preemption_grace_seconds,
                    claim_window_seconds: self.config.lease_preemption_claim_window_seconds,
                };
                return Ok(json!(self
                    .repo
                    .request_preemption(&request, &eligible)
                    .await
                    .map_err(DataError::into_domain)?));
            }
            "execute_preemption" => {
                return Ok(json!(self
                    .repo
                    .execute_preemption(&req, &eligible)
                    .await
                    .map_err(DataError::into_domain)?));
            }
            "claim_node" => self
                .repo
                .claim_node(&req, &eligible)
                .await
                .map_err(DataError::into_domain)?,
            _ => return Err(DomainError::BadRequest("unknown lease action".into()).into()),
        };
        let mut payload = json!(lease);
        self.annotate_claim(session, &lease.task_id, &mut payload)
            .await;
        Ok(payload)
    }

    pub(super) async fn handle_claim_next_node(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        let agent_id = resolve_agent_id(session, args)?;
        let member_key = session
            .auth
            .member_id
            .clone()
            .unwrap_or_else(|| canonical_member_from_agent(&agent_id));
        let query = planner_tools::claim_query(args)?;
        let model = optional_present_str(args, "model_id")?.unwrap_or("unknown");
        let (available_minutes, max_verify_attempts) = bounds::claim_budgets(args)?;
        let tier_snapshot = self.config.model_tiers.snapshot();
        let allowed_tiers = self.config.model_tiers.eligible_minima_for_snapshot(
            &session.auth,
            model,
            &tier_snapshot,
        )?;
        let (model_family, harness, harness_version) = bounds::claim_attribution_fields(args)?;
        let candidates = match &self.config.planner_tools {
            Some(preview) => {
                preview
                    .claim_candidates(session, &query, now, &tier_snapshot)
                    .await?
            }
            None => {
                return Err(DomainError::ServiceUnavailable(
                    "dispatch preview is required to claim the next node".into(),
                )
                .into())
            }
        };
        let max_active_leases_per_member =
            self.config.active_lease_limit(session, &member_key).await;
        let lease = self
            .repo
            .claim_next_node(&ClaimNextNodeRequest {
                task_ids: query.task_ids,
                exclude_task_ids: query.exclude_task_ids,
                required_tags: query.required_tags,
                candidates,
                agent_id,
                member_key,
                model_id: model.into(),
                allowed_tiers,
                model_family,
                harness,
                harness_version,
                available_minutes,
                max_verify_attempts,
                lease_ttl_seconds: self.config.default_lease_ttl_seconds,
                initial_activity_ttl_seconds: self.config.initial_activity_ttl_seconds,
                now,
                max_active_leases_per_member,
            })
            .await;
        Ok(match lease {
            Ok(Some(lease)) => {
                let mut reply = json!(lease);
                self.annotate_claim(session, &lease.task_id, &mut reply)
                    .await;
                reply["dispatched"] = json!(true);
                reply
            }
            Err(ref error @ DataError::ReclaimCooldown(seconds)) => json!({
                "node_id": null,
                "claimed": false,
                "dispatched": false,
                "reason": error.to_string(),
                "retry_after_seconds": seconds,
            }),
            Err(error) => return Err(error.into_domain().into()),
            Ok(None) => {
                let mode = self
                    .repo
                    .current_schedule_mode(now)
                    .await
                    .unwrap_or_else(|_| "normal".into());
                if mode == "pause" {
                    json!({
                        "node_id": null,
                        "claimed": false,
                        "dispatched": false,
                        "schedule_mode": "pause",
                        "reason": "dispatch is restricted by schedule mode 'pause'"
                    })
                } else {
                    json!({
                        "node_id": null,
                        "claimed": false,
                        "dispatched": false,
                        "reason": "No eligible node matched the filters and model tier. Omitting model_id selects tier U."
                    })
                }
            }
        })
    }

    pub(super) async fn handle_renew_lease(
        &self,
        session: &McpSession,
        args: &Value,
        clock: DispatchClock,
    ) -> Result<Value, NativeToolError> {
        let node_id = required_str(args, "node_id")?;
        let agent_id = resolve_agent_id(session, args)?;
        let lease_epoch = optional_i32(args, "lease_epoch")?;
        let is_planner = session.auth.planner() && !session.is_instance();
        let custom_ttl = optional_positive_f64(args, "lease_ttl_seconds")?;
        let lease_ttl_seconds = if is_planner {
            custom_ttl.unwrap_or(PLANNER_DEFAULT_LEASE_TTL_SECONDS)
        } else {
            self.config.default_lease_ttl_seconds
        };
        let status = self
            .repo
            .renew_lease(&RenewLeaseRequest {
                node_id: node_id.to_string(),
                agent_id,
                lease_epoch,
                lease_ttl_seconds,
                now: clock.now(),
                planner_override: is_planner,
            })
            .await
            .map_err(DataError::into_domain)?;
        Ok(json!(status))
    }

    pub(super) async fn handle_get_lease_status(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        let node_id = required_str(args, "node_id")?;
        let agent_id = if args.get("agent_id").is_some() || session.is_instance() {
            Some(resolve_agent_id(session, args)?)
        } else {
            None
        };
        let status = self
            .repo
            .get_lease_status(node_id, agent_id.as_deref(), now)
            .await
            .map_err(DataError::into_domain)?
            .ok_or_else(|| DomainError::NotFound(format!("node {node_id}")))?;
        let mut payload = json!(status);
        if status.status == "VERIFYING" {
            if let Some(job) = self
                .verifying_jobs(session)
                .await?
                .into_iter()
                .find(|j| j["node_id"] == node_id)
            {
                payload["verification"] = job;
            }
        }
        Ok(payload)
    }

    pub(super) async fn handle_list_open_nodes(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        let task_id = required_str(args, "task_id")?;
        let after = optional_nonempty_str(args, "after_node_id")?;
        let limit = optional_i64(args, "limit")?;
        if limit.is_some_and(|n| !(1..=200).contains(&n)) {
            return Err(DomainError::BadRequest("limit must be between 1 and 200".into()).into());
        }
        if after.is_some() && limit.is_none() {
            return Err(DomainError::BadRequest("after_node_id requires limit".into()).into());
        }
        // Fetch one extra row to detect another page without counting the whole task.
        let mut items = self
            .repo
            .list_open_nodes_page(task_id, now, after, limit.map(|n| n + 1))
            .await
            .map_err(DataError::into_domain)?;
        let mut reply = json!({"task_id": task_id});
        if let Some(limit) = limit {
            let more = items.len() > limit as usize;
            items.truncate(limit as usize);
            reply["next_after_node_id"] = if more {
                json!(items.last().map(|item| &item.node_id))
            } else {
                Value::Null
            };
        }
        let mut nodes: Vec<_> = items.into_iter().map(|item| json!(item)).collect();
        if let Some(hint) = self.annotate_work(session, task_id, &mut nodes).await {
            reply["submission_capacity"] = hint;
        }
        reply["nodes"] = Value::Array(nodes);
        Ok(reply)
    }

    pub(super) async fn handle_list_active_leases(
        &self,
        session: &McpSession,
        args: &Value,
        now: f64,
    ) -> Result<Value, NativeToolError> {
        let member = session
            .auth
            .member_id
            .as_deref()
            .or_else(|| optional_str(args, "member_id"))
            .ok_or_else(|| {
                DomainError::BadRequest("authenticated member identity required".into())
            })?;
        let leases = self
            .repo
            .list_active_leases(member, now)
            .await
            .map_err(DataError::into_domain)?;
        Ok(
            json!({"member_id": member, "leases": leases, "verifying_jobs": self.verifying_jobs(session).await?}),
        )
    }
}
