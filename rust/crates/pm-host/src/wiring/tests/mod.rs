mod planner_permission_wiring_tests;

use super::*;

#[tokio::test]
async fn stopped_prover_keeps_committed_result_if_broadcasts_fail_or_stall() {
    let pulse = ProverPulseResult {
        agent_id: "test-agent".into(),
        stop: true,
        enabled: true,
        node_id: None,
        broadcasts: None,
    };
    let error = DomainError::ServiceUnavailable("broadcast query timed out".into());
    assert_eq!(
        attach_prover_broadcasts(pulse.clone(), std::future::ready(Err(error.clone())))
            .await
            .unwrap(),
        pulse,
    );
    assert_eq!(
        attach_prover_broadcasts(pulse.clone(), std::future::pending())
            .await
            .unwrap(),
        pulse,
    );
    let feed = serde_json::json!({"notices": [], "schedule": {"generation": 1}});
    let stopped_pulse =
        attach_prover_broadcasts(pulse.clone(), std::future::ready(Ok(feed.clone())))
            .await
            .unwrap();
    assert_eq!(stopped_pulse.broadcasts, Some(feed.clone()));

    let running_pulse = ProverPulseResult {
        stop: false,
        ..pulse
    };
    assert_eq!(
        attach_prover_broadcasts(
            running_pulse.clone(),
            std::future::ready(Err(error.clone()))
        )
        .await
        .unwrap_err(),
        error,
    );
    let running_pulse = attach_prover_broadcasts(running_pulse, async {
        tokio::time::sleep(STOP_BROADCAST_BUDGET * 2).await;
        Ok(feed.clone())
    })
    .await
    .unwrap();
    assert_eq!(running_pulse.broadcasts, Some(feed));
}
