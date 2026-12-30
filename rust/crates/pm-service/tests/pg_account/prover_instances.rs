#[tokio::test]
async fn prover_instances_lifecycle_matches_instances_py() {
    let Some((_pool, repo, cleanup)) = fixture().await else {
        return;
    };
    let svc = ProverInstanceService::new(repo, 4).with_secrets(FixedSecrets::new());

    // Snapshot auto-creates slot 1
    let snap = svc.snapshot("Ada", true, 100.0).await.unwrap();
    assert_eq!(snap.desired_count, 1);
    assert_eq!(snap.agents.len(), 1);
    assert_eq!(snap.agents[0].status, "offline");

    // Scale to 2 slots
    let snap2 = svc
        .configure("Ada", ProverConfigureCommand::Count(2), 101.0)
        .await
        .unwrap();
    assert_eq!(snap2.desired_count, 2);
    assert_eq!(snap2.agents.len(), 2);

    // Attach slot 1
    let attached = svc.attach("Ada", "issuer_hash_1", 1, 102.0).await.unwrap();
    assert!(attached.token.starts_with(PROVER_SESSION_PREFIX));

    // Double attach while online -> Conflict
    let conflict = svc
        .attach("Ada", "issuer_hash_2", 1, 110.0)
        .await
        .unwrap_err();
    assert!(matches!(conflict, DomainError::Conflict(_)));

    // Activity snapshot shows online + access_id
    let act = svc.snapshot("Ada", true, 115.0).await.unwrap();
    assert_eq!(act.online_count, Some(1));
    let access_id = act.agents[0].access_id.clone().unwrap();

    // Pulse succeeds while within TTL, then disconnect stops & clears session
    let session_hash = sha256_hex(&attached.token);
    let beat = svc.pulse(&session_hash, false, 120.0).await.unwrap();
    assert!(!beat.stop);
    assert!(beat.enabled);

    // Revoke with wrong access_id -> Conflict; right access_id -> OK
    assert!(matches!(
        svc.revoke("Ada", &attached.agent_id, "wrong_id", 121.0)
            .await
            .unwrap_err(),
        DomainError::Conflict(_)
    ));
    svc.revoke("Ada", &attached.agent_id, &access_id, 122.0)
        .await
        .unwrap();
    let after = svc.snapshot("Ada", false, 123.0).await.unwrap();
    assert!(!after.agents[0].enabled);
    assert_eq!(after.agents[0].status, "offline");
    cleanup.finish().await;
}
