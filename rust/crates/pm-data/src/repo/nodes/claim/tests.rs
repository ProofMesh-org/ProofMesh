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
}
