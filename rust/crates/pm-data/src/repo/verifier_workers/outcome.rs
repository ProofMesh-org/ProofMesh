use super::*;

pub(in crate::repo) async fn apply_worker_outcome(
    db: &mut PgConnection,
    update: &RecordWorkerOutcome,
    policy: Option<&HealthPolicyConfig>,
) -> Result<Option<AutoCooldownDecision>, DataError> {
    let mut update = update.clone();
    let lean_diag = i32::from(update.execution_class == Some(ExecutionClass::LeanDiag));
    let env_fault = i32::from(update.execution_class == Some(ExecutionClass::EnvFault));
    let resource = i32::from(update.execution_class == Some(ExecutionClass::ResourceLimit));
    let transport = i32::from(update.execution_class == Some(ExecutionClass::Transport));
    let normal = update.ok || update.execution_class == Some(ExecutionClass::LeanDiag);

    // UPDATE serializes completions for this worker. RETURNING observes
    // the increment made by this transaction, including earlier commits.
    let (streak, level, until) = sqlx::query_as(UPDATE_WORKER_OUTCOME)
        .bind(i32::from(update.ok))
        .bind(lean_diag)
        .bind(env_fault)
        .bind(resource)
        .bind(transport)
        .bind(update.duration_ms.max(0))
        .bind(update.now)
        .bind(env_fault)
        .bind(&update.worker_id)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(|| DataError::NotFound(format!("worker {}", update.worker_id)))?;
    let cooldown = update.apply_env_streak(policy, streak, level, until);

    if normal {
        // A completion from an earlier claim cannot lift an active cooldown.
        sqlx::query(RESET_EXPIRED_COOLDOWN_ON_HEALTHY_COMPLETION)
            .bind(update.now)
            .bind(&update.worker_id)
            .execute(&mut *db)
            .await?;
    }

    if let Some(until) = update.auto_cooldown_until {
        let reason = update
            .auto_cooldown_reason
            .as_deref()
            .unwrap_or("ENV_FAULT_STREAK");
        let level = update.auto_cooldown_level.unwrap_or(1);
        sqlx::query(APPLY_AUTO_COOLDOWN)
            .bind(until)
            .bind(reason)
            .bind(level)
            .bind(&update.worker_id)
            .execute(&mut *db)
            .await?;
    }

    if let Some(ref event) = update.health_event {
        insert_health_event(db, event).await?;
    }

    Ok(cooldown)
}
