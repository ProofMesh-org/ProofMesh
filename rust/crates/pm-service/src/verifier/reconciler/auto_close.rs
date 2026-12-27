//! Bounded draft-verifier probes for independent, newly proposed child goals.
//!
//! Draft results only nominate child IDs. The caller persists those IDs with the
//! original request and must run the ordinary trusted glue verification after
//! `inline_candidates` before committing anything.

use super::super::{
    assembly::{
        assemble_leaf_obligation, glue_child_proposition_type, normalize_lean_binder_base,
        AssembledLeanLeaf,
    },
    client::{TrustedJobStatus, VerifierLeanPayload, VerifierRequestEnvelope},
    ExternalVerifierBridge,
};
use super::{contract_identifier, random_job_id};
use crate::metrics::{ImportPath, ImportProfile};
use pm_data::ExternalVerifierRepository;
use pm_domain::{
    ChildNodeSpec, CommitDecompositionRequest, DecompositionVerificationContext, DomainError,
};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

const AUTO_CLOSE_BUDGET: Duration = Duration::from_secs(8);
const MAX_DRAFT_COMPILES: usize = 4;
const DRAFT_PROBE_WAIT: Duration = Duration::from_secs(4);
const CANDIDATE: &str = "by\n  set_option maxHeartbeats 50000 in\n    first | trivial | rfl | simp";

// Original assembly already rejects collisions with shared nodes and parent
// prerequisites. Neither end of a sibling edge can be removed independently.
fn independent_children(req: &CommitDecompositionRequest) -> Vec<&ChildNodeSpec> {
    let referenced: BTreeSet<_> = req.children.iter().flat_map(|c| &c.depends_on).collect();
    req.children
        .iter()
        .filter(|c| c.depends_on.is_empty() && !referenced.contains(&c.node_id))
        .collect()
}

fn draft_request(
    assembled: AssembledLeanLeaf,
    ctx: &DecompositionVerificationContext,
    child: &ChildNodeSpec,
    environment_id: &str,
    req: &CommitDecompositionRequest,
) -> Result<VerifierLeanPayload, DomainError> {
    let job_id = random_job_id()?;
    Ok(VerifierLeanPayload {
        request: VerifierRequestEnvelope {
            schema_version: 1,
            request_id: format!("pmjob-{}", &job_id[3..]),
            project_id: contract_identifier("task", &ctx.leaf.task_id),
            bench_id: "lean4-auto-close".into(),
            manifest_version: "1".into(),
            work_id: contract_identifier("node", &child.node_id),
            work_version: u64::try_from(ctx.leaf.node_version.max(1)).unwrap_or(1),
            delivery_id: job_id,
            capability: "lean4:l1-draft".into(),
            environment_id: environment_id.to_owned(),
            content_sha256: assembled.content_sha256,
        },
        source: assembled.source,
        signatures: vec![assembled.signature],
        allowed_imports: assembled.allowed_imports,
        target_module: None,
        allow_sorry: false,
        submitter_member_id: Some(req.member_key.clone()),
    })
}

impl<R: ExternalVerifierRepository> ExternalVerifierBridge<R> {
    /// Probe a small number of standalone tactics through the existing unsigned
    /// draft protocol. No candidate is persisted or treated as verified here.
    pub(super) async fn auto_close_candidates(
        &self,
        ctx: &DecompositionVerificationContext,
        req: &CommitDecompositionRequest,
    ) -> Vec<String> {
        let started = Instant::now();
        let Some((_, environment)) = self
            .api
            .trusted_scope()
            .filter(|_| self.api.supports_draft())
        else {
            return Vec::new();
        };
        let eligible = independent_children(req);
        let eligible_count = eligible.len();
        let mut probes = 0;
        let mut closed = Vec::new();
        for child in eligible {
            if probes >= MAX_DRAFT_COMPILES || started.elapsed() >= AUTO_CLOSE_BUDGET {
                break;
            }
            // Use the child's own persisted imports (or the task defaults)
            // and prelude, never sibling hypotheses, parent deps or glue helpers.
            let mut leaf = ctx.leaf.clone();
            leaf.node_id = child.node_id.clone();
            leaf.node_imports = child.imports.clone();
            leaf.deps.clear();
            let Ok(ty) = glue_child_proposition_type(&child.statement) else {
                continue;
            };
            leaf.statement = ty;
            let Ok(assembled) = assemble_leaf_obligation(&leaf, CANDIDATE, "", None) else {
                continue;
            };
            let profile = ImportProfile::classify(&assembled.effective_imports);
            let Ok(payload) = draft_request(assembled, ctx, child, environment, req) else {
                break;
            };
            probes += 1;
            let remaining = AUTO_CLOSE_BUDGET.saturating_sub(started.elapsed());
            let result = tokio::time::timeout(remaining.min(DRAFT_PROBE_WAIT), async {
                self.import_metrics.record(ImportPath::Draft, profile);
                self.api.enqueue_trusted_lean(&payload).await?;
                loop {
                    match self.api.poll_trusted_status(&payload.request).await? {
                        TrustedJobStatus::DraftCompleted { outcome, .. } => {
                            return Ok::<_, DomainError>(outcome == "passed")
                        }
                        TrustedJobStatus::Pending { .. } => {
                            tokio::time::sleep(Duration::from_millis(100)).await
                        }
                        _ => return Ok(false),
                    }
                }
            })
            .await;
            if matches!(result, Ok(Ok(true))) {
                closed.push(child.node_id.clone());
            }
        }
        tracing::info!(
            operation = %req.operation,
            candidates = eligible_count,
            draft_compiles = probes,
            draft_hits = closed.len(),
            elapsed_ms = started.elapsed().as_millis() as u64,
            "decomposition auto-close draft probes finished"
        );
        closed
    }
}

/// Inline only the listed, previously draft-elaborated candidates. The trusted
/// verifier still validates the rebuilt complete glue before persistence.
pub(super) fn inline_candidates(
    req: &mut CommitDecompositionRequest,
    ids: &[String],
) -> Result<(), DomainError> {
    let mut generated = String::new();
    let mut have_bindings = String::new();
    for child in req.children.iter().filter(|c| ids.contains(&c.node_id)) {
        let ty = glue_child_proposition_type(&child.statement)?;
        let binder = normalize_lean_binder_base(&child.node_id);
        // Keep existing requests byte-stable. The apostrophe separates
        // encoded IDs from all legacy autoClosed_ names.
        let helper = if binder == child.node_id {
            format!("autoClosed_{binder}")
        } else {
            format!("autoClosed'{}", hex::encode(child.node_id.as_bytes()))
        };
        // A separate declaration before the author's helpers keeps the tactic
        // out of the scope of any remaining hypotheses, even on a draft misfire.
        generated.push_str(&format!("theorem {helper} : {ty} := {CANDIDATE}\n"));
        have_bindings.push_str(&format!("  have {binder} : {ty} := @{helper}\n"));
    }
    req.glue_helpers = format!("{}\n{}", generated, req.glue_helpers);
    let existing = req.glue_proof.trim();
    let existing_term = existing
        .lines()
        .map(|line| format!("    {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    req.glue_proof = format!("by\n{have_bindings}  exact (\n{existing_term}\n  )");
    req.children.retain(|c| !ids.contains(&c.node_id));
    if req
        .keep_child_id
        .as_deref()
        .is_some_and(|id| ids.iter().any(|candidate| candidate == id))
    {
        req.keep_child_id = None;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pm_domain::ChildNodeSpec;

    fn child(id: &str, depends_on: &[&str]) -> ChildNodeSpec {
        ChildNodeSpec {
            node_id: id.into(),
            statement: "True".into(),
            depends_on: depends_on.iter().map(|x| (*x).into()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn independent_filter_skips_shared_and_dependency_neighbors() {
        let req = CommitDecompositionRequest {
            operation: "submit_skeleton".into(),
            children: vec![
                child("base", &[]),
                child("dependent", &["base"]),
                child("independent", &[]),
            ],
            shared_child_ids: vec!["shared".into()],
            ..Default::default()
        };
        let ids: Vec<_> = independent_children(&req)
            .iter()
            .map(|x| x.node_id.as_str())
            .collect();
        assert_eq!(ids, vec!["independent"]);
    }

    #[test]
    fn inline_removes_only_selected_child_and_clears_disappearing_keep() {
        let mut req = CommitDecompositionRequest {
            operation: "submit_refinement".into(),
            glue_proof: "by exact easy".into(),
            children: vec![child("easy", &[]), child("hard", &[])],
            keep_child_id: Some("easy".into()),
            ..Default::default()
        };
        inline_candidates(&mut req, &["easy".into()]).unwrap();
        assert_eq!(
            req.children
                .iter()
                .map(|c| c.node_id.as_str())
                .collect::<Vec<_>>(),
            vec!["hard"]
        );
        assert!(req
            .glue_helpers
            .contains("theorem autoClosed_easy : (True)"));
        assert!(req
            .glue_proof
            .contains("have easy : (True) := @autoClosed_easy"));
        assert!(req.glue_proof.contains("exact (\n    by exact easy"));
        assert_eq!(req.keep_child_id, None);
    }

    #[test]
    fn inline_uses_assembly_binder_for_punctuated_ids_and_disjoint_helper_names() {
        let mut req = CommitDecompositionRequest {
            operation: "submit_refinement".into(),
            glue_proof: "by exact c_a_b".into(),
            children: vec![child("c-a:b", &[])],
            ..Default::default()
        };
        inline_candidates(&mut req, &["c-a:b".into()]).unwrap();
        assert!(req.glue_proof.contains("have c_a_b : (True)"));
        assert!(req
            .glue_helpers
            .contains("theorem autoClosed'632d613a62 : (True)"));
        assert!(!req.glue_helpers.contains("autoClosed_c_a_b"));
    }
}
