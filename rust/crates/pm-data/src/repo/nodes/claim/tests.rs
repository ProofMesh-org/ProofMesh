use super::*;

#[test]
fn initial_claim_caps_lease_expiry_to_initial_activity_deadline() {
    let now = 1_700_000_000.0;
    let (lease_exp, init_dl) = initial_claim_expiries(now, now + 1800.0, 600.0, false);
    assert_eq!(lease_exp, now + 600.0);
    assert_eq!(init_dl, Some(now + 600.0));

    // When schedule cap is tighter than initial_activity_ttl, both clamp to schedule cap.
    let (tight_exp, tight_dl) = initial_claim_expiries(now, now + 120.0, 600.0, false);
    assert_eq!(tight_exp, now + 120.0);
    assert_eq!(tight_dl, Some(now + 120.0));

    // Planner override or non-positive initial_activity_ttl grants full TTL with no init deadline.
    let (planner_exp, planner_dl) = initial_claim_expiries(now, now + 7200.0, 600.0, true);
    assert_eq!(planner_exp, now + 7200.0);
    assert_eq!(planner_dl, None);

    let (disabled_exp, disabled_dl) = initial_claim_expiries(now, now + 1800.0, 0.0, false);
    assert_eq!(disabled_exp, now + 1800.0);
    assert_eq!(disabled_dl, None);
}

#[test]
fn renew_respects_initial_activity_window_without_shrinking_existing_lease() {
    let t0 = 1_700_000_000.0;
    let t1 = t0 + 100.0;

    // Fresh claim (expiry == init_dl == t0 + 600): renew before first activity does not shrink
    // and does not bypass the initial-activity cap.
    let renewed = compute_renew_expiry(
        t1,
        1800.0,
        Some(t0 + 600.0),
        Some(t0 + 600.0),
        false,
        t1 + 1800.0,
        None,
    );
    assert_eq!(renewed, t0 + 600.0);

    // Once substantive activity clears initial_activity_deadline_at, renew extends to full TTL.
    let extended =
        compute_renew_expiry(t1, 1800.0, Some(t0 + 600.0), None, false, t1 + 1800.0, None);
    assert_eq!(extended, t1 + 1800.0);

    // Pre-fix legacy in-flight lease where old_expiry > init_dl must never shrink on renew.
    let legacy = compute_renew_expiry(
        t1,
        1800.0,
        Some(t0 + 1800.0),
        Some(t0 + 600.0),
        false,
        t1 + 1800.0,
        None,
    );
    assert_eq!(legacy, t0 + 1800.0);

    // Planner override always gets full custom/planner TTL.
    let planner = compute_renew_expiry(
        t1,
        7200.0,
        Some(t0 + 600.0),
        Some(t0 + 600.0),
        true,
        t1 + 1800.0,
        None,
    );
    assert_eq!(planner, t1 + 7200.0);

    let budgeted =
        compute_renew_expiry(t1, 7200.0, None, None, true, t1 + 7200.0, Some(t0 + 600.0));
    assert_eq!(budgeted, t0 + 600.0);

    // Non-shrinking when an existing lease is already beyond now + ttl, still capped at session_deadline.
    let non_shrinking_planner = compute_renew_expiry(
        t1,
        1800.0,
        Some(t0 + 5000.0),
        None,
        true,
        t0 + 5000.0,
        Some(t0 + 6000.0),
    );
    assert_eq!(non_shrinking_planner, t0 + 5000.0);

    let clamped_existing = compute_renew_expiry(
        t1,
        1800.0,
        Some(t0 + 5000.0),
        None,
        true,
        t0 + 5000.0,
        Some(t0 + 2100.0),
    );
    assert_eq!(clamped_existing, t0 + 2100.0);
}

#[test]
fn checkpoint_keep_lease_extends_without_shrinking_and_respects_deadlines() {
    let t0 = 1_700_000_000.0;
    let t1 = t0 + 120.0;

    assert_eq!(
        effective_checkpoint_lease_ttl(None),
        DEFAULT_CHECKPOINT_LEASE_TTL_SECONDS
    );
    assert_eq!(
        effective_checkpoint_lease_ttl(Some(0.0)),
        DEFAULT_CHECKPOINT_LEASE_TTL_SECONDS
    );
    assert_eq!(
        effective_checkpoint_lease_ttl(Some(-10.0)),
        DEFAULT_CHECKPOINT_LEASE_TTL_SECONDS
    );
    assert_eq!(
        effective_checkpoint_lease_ttl(Some(f64::NAN)),
        DEFAULT_CHECKPOINT_LEASE_TTL_SECONDS
    );
    assert_eq!(effective_checkpoint_lease_ttl(Some(900.0)), 900.0);

    // Substantive checkpoint clears initial_activity_deadline_at and extends lease_expires_at.
    let extended =
        compute_checkpoint_keep_lease_expiry(t1, Some(t0 + 600.0), None, t1 + 1800.0, None);
    assert_eq!(extended, t1 + 1800.0);

    // Capped at session_deadline_at when set.
    let capped = compute_checkpoint_keep_lease_expiry(
        t1,
        Some(t0 + 600.0),
        None,
        t1 + 1800.0,
        Some(t0 + 1500.0),
    );
    assert_eq!(capped, t0 + 1500.0);

    // Never shrinks an already longer lease below session_deadline_at.
    let preserved = compute_checkpoint_keep_lease_expiry(
        t1,
        Some(t0 + 5000.0),
        None,
        t1 + 1800.0,
        Some(t0 + 6000.0),
    );
    assert_eq!(preserved, t0 + 5000.0);

    // Blank checkpoint retains initial_activity_deadline_at and does not bypass it.
    let blank_bounded = compute_checkpoint_keep_lease_expiry(
        t1,
        Some(t0 + 600.0),
        Some(t0 + 600.0),
        t1 + 1800.0,
        None,
    );
    assert_eq!(blank_bounded, t0 + 600.0);
}

#[test]
fn failure_transition_records_first_false_corroborates_second_family_and_respects_versions() {
    use handoff::{compute_failure_transition, normalize_model_family};

    assert_eq!(normalize_model_family(""), None);
    assert_eq!(normalize_model_family("  "), None);
    assert_eq!(normalize_model_family("unknown"), None);
    assert_eq!(normalize_model_family(" UNKNOWN "), None);
    assert_eq!(
        normalize_model_family(" Claude "),
        Some("claude".to_string())
    );

    // First STATEMENT_FALSE records normalized family & version, releases to OPEN, closes FAILED_FALSE.
    let (fam, first) =
        compute_failure_transition("STATEMENT_FALSE", true, 1, " Claude ", None, None, None);
    assert_eq!(fam.as_deref(), Some("claude"));
    assert_eq!(first.next_status, "OPEN");
    assert_eq!(first.next_first_false_family.as_deref(), Some("claude"));
    assert_eq!(first.next_first_false_version, Some(1));
    assert_eq!(first.session_outcome, "FAILED_FALSE");
    assert!(!first.corroborated_false);

    // Same family on same version does NOT trigger NEEDS_REPLAN.
    let (_, same) = compute_failure_transition(
        "STATEMENT_FALSE",
        true,
        1,
        "CLAUDE",
        None,
        Some("claude"),
        Some(1),
    );
    assert_eq!(same.next_status, "OPEN");
    assert_eq!(same.next_first_false_family.as_deref(), Some("claude"));
    assert_eq!(same.next_first_false_version, Some(1));
    assert_eq!(same.session_outcome, "FAILED_FALSE");
    assert!(!same.corroborated_false);

    // Unknown family does NOT corroborate and preserves prior first_false_family.
    let (unk_fam, unk) = compute_failure_transition(
        "STATEMENT_FALSE",
        true,
        1,
        "unknown",
        Some("unknown"),
        Some("claude"),
        Some(1),
    );
    assert_eq!(unk_fam, None);
    assert_eq!(unk.next_status, "OPEN");
    assert_eq!(unk.next_first_false_family.as_deref(), Some("claude"));
    assert_eq!(unk.next_first_false_version, Some(1));
    assert_eq!(unk.session_outcome, "FAILED_FALSE");
    assert!(!unk.corroborated_false);

    // Different family (including fallback from node.model_family) corroborates -> NEEDS_REPLAN.
    let (fb_fam, second) = compute_failure_transition(
        "STATEMENT_FALSE",
        true,
        1,
        "unknown",
        Some("GPT"),
        Some("claude"),
        Some(1),
    );
    assert_eq!(fb_fam.as_deref(), Some("gpt"));
    assert_eq!(second.next_status, "NEEDS_REPLAN");
    assert_eq!(second.next_first_false_family.as_deref(), Some("claude"));
    assert_eq!(second.next_first_false_version, Some(1));
    assert_eq!(second.session_outcome, "FAILED_FALSE");
    assert!(second.corroborated_false);

    // Stale first_false_version from prior version starts fresh instead of triggering NEEDS_REPLAN.
    let (_, stale) = compute_failure_transition(
        "STATEMENT_FALSE",
        true,
        2,
        "gpt",
        None,
        Some("claude"),
        Some(1),
    );
    assert_eq!(stale.next_status, "OPEN");
    assert_eq!(stale.next_first_false_family.as_deref(), Some("gpt"));
    assert_eq!(stale.next_first_false_version, Some(2));
    assert_eq!(stale.session_outcome, "FAILED_FALSE");
    assert!(!stale.corroborated_false);

    // release=false records first_false_family on first claim while keeping LEASED;
    // second family with release=false keeps LEASED and preserves original first_false_family.
    let (_, keep_first) =
        compute_failure_transition("STATEMENT_FALSE", false, 1, "claude", None, None, None);
    assert_eq!(keep_first.next_status, "LEASED");
    assert_eq!(
        keep_first.next_first_false_family.as_deref(),
        Some("claude")
    );
    assert_eq!(keep_first.next_first_false_version, Some(1));
    assert!(keep_first.update_false_claim_on_keep_lease);

    let (_, keep_second) = compute_failure_transition(
        "STATEMENT_FALSE",
        false,
        1,
        "gpt",
        None,
        Some("claude"),
        Some(1),
    );
    assert_eq!(keep_second.next_status, "LEASED");
    assert_eq!(
        keep_second.next_first_false_family.as_deref(),
        Some("claude")
    );
    assert!(!keep_second.update_false_claim_on_keep_lease);

    // Non-falsification failure classes keep outcome='FAILED' and never touch first_false_* or NEEDS_REPLAN.
    for class in [
        "LOCAL_STUCK",
        "TACTIC_TIMEOUT",
        "HYPOTHESIS_WEAK",
        "MISSING_HYPOTHESIS",
        "MISSING_MATHLIB_LEMMA",
        "OOM_BLOWUP",
    ] {
        let (_, non_false) =
            compute_failure_transition(class, true, 1, "gpt", None, Some("claude"), Some(1));
        assert_eq!(non_false.next_status, "OPEN", "{class}");
        assert_eq!(
            non_false.next_first_false_family.as_deref(),
            Some("claude"),
            "{class}"
        );
        assert_eq!(non_false.next_first_false_version, Some(1), "{class}");
        assert_eq!(non_false.session_outcome, "FAILED", "{class}");
        assert!(!non_false.corroborated_false, "{class}");
    }
}

#[test]
fn planner_override_bypasses_dispatch_pause_only_for_active_tasks() {
    assert!(!task_permits_claim("ACTIVE", 0, false));
    assert!(task_permits_claim("ACTIVE", 0, true));
    assert!(!task_permits_claim("ARCHIVED", 1, true));
    assert!(!task_permits_claim("MERGED", 0, true));
}

#[test]
fn task_matches_claim_policy_checks_status_dispatch_and_required_tags() {
    assert!(task_matches_claim_policy("ACTIVE", 1, "[]", &[]).unwrap());
    assert!(!task_matches_claim_policy("ACTIVE", 0, "[]", &[]).unwrap());
    assert!(!task_matches_claim_policy("ARCHIVED", 1, "[]", &[]).unwrap());
    assert!(!task_matches_claim_policy("MERGED", 1, "[]", &[]).unwrap());

    let required = vec!["algebra".to_string(), "easy".to_string()];
    assert!(
        task_matches_claim_policy("ACTIVE", 1, r#"["easy","algebra","extra"]"#, &required).unwrap()
    );
    assert!(!task_matches_claim_policy("ACTIVE", 1, r#"["algebra"]"#, &required).unwrap());
}

#[test]
fn claim_paths_lock_nodes_before_tasks_for_share() {
    let claim_src = include_str!("../claim.rs");
    let sql_src = include_str!("sql.rs").replace("\r\n", "\n");
    assert!(
        sql_src.contains("FROM tasks\nWHERE task_id = $1\nFOR SHARE"),
        "LOCK_TASK_FOR_CLAIM_SHARE must lock tasks FOR SHARE"
    );

    let claim_node_start = claim_src
        .find("pub(super) async fn claim_node(")
        .expect("claim_node present");
    let claim_next_start = claim_src
        .find("pub(super) async fn claim_next_node(")
        .expect("claim_next_node present");

    let claim_node_body = &claim_src[claim_node_start..claim_next_start];
    let node_lock_pos = claim_node_body
        .find("LOCK_NODE_FOR_CLAIM")
        .expect("claim_node locks nodes");
    let task_lock_pos = claim_node_body
        .find("LOCK_TASK_FOR_CLAIM_SHARE")
        .expect("claim_node locks tasks FOR SHARE");
    assert!(
        node_lock_pos < task_lock_pos,
        "claim_node must lock nodes ({node_lock_pos}) before tasks FOR SHARE ({task_lock_pos})"
    );

    let claim_next_body = &claim_src[claim_next_start..];
    let select_cand_pos = claim_next_body
        .find("select_next_claim_candidate_batch")
        .expect("claim_next_node selects & locks candidate node");
    let next_task_lock_pos = claim_next_body
        .find("LOCK_TASK_FOR_CLAIM_SHARE")
        .expect("claim_next_node locks tasks FOR SHARE");
    let update_node_pos = claim_next_body
        .find("update_claimed_next_node")
        .expect("claim_next_node updates node only after task FOR SHARE");
    assert!(
        select_cand_pos < next_task_lock_pos && next_task_lock_pos < update_node_pos,
        "claim_next_node must lock node ({select_cand_pos}) < tasks FOR SHARE ({next_task_lock_pos}) < update node ({update_node_pos})"
    );
}

#[test]
fn cooldown_rounds_up_and_allows_the_exact_deadline() {
    let deadline = 1_700_000_300.25;
    assert_eq!(retry_after_seconds(deadline, deadline - 300.), Some(300));
    assert_eq!(retry_after_seconds(deadline, deadline - 1.01), Some(2));
    assert_eq!(retry_after_seconds(deadline, deadline - 0.001), Some(1));
    assert_eq!(retry_after_seconds(deadline, deadline), None);
    assert_eq!(retry_after_seconds(deadline, deadline + 1.), None);
}
