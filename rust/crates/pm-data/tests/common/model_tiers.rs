use pm_data::{apply_schema_migrations, DataError, ModelTierRow, PgPoolHandle, PgRepositories};
use pm_domain::SchemaMigrationBundle;
use std::collections::BTreeMap;

pub async fn check(pool: &PgPoolHandle, bundle: &SchemaMigrationBundle) {
    let repo = PgRepositories::new(pool.clone());
    let rule = |k: &str, v: &str| (k.to_owned(), v.to_owned());
    // The first rule must also roll back if two keys resolve to the same model.
    let duplicate = [
        rule("partial", "S"),
        rule("gemini-neon", "B"),
        rule("gemini-4-neon", "C"),
    ];
    assert!(matches!(
        repo.init_model_tiers(&duplicate, &BTreeMap::new()).await,
        Err(DataError::Conflict(_))
    ));
    let global = [
        rule("g*", "B"),
        rule("gemini-*", "C"),
        rule("gemini-neon", "A"),
        rule("minimax-m4", "B"),
    ];
    let members = BTreeMap::from([(
        "alice".to_string(),
        vec![rule("k3.1-pro", "S"), rule("private-model", "C")],
    )]);
    let first = repo.init_model_tiers(&global, &members).await.unwrap();
    assert!(first.audit.is_empty());
    assert_eq!(first.models.len(), 61);
    assert_eq!(
        first.models.iter().map(|m| m.aliases.len()).sum::<usize>(),
        7
    );
    assert_eq!(first.tier_overrides, global[..2]);
    assert_eq!(
        first.member_tier_overrides["alice"],
        [rule("kimi-k3.1-pro", "S"), rule("private-model", "C")]
    );
    for (id, tier, source) in [
        ("claude-opus-5-6", "S", "catalog"),
        ("claude-sonnet-5-6", "A", "catalog"),
        ("deepseek-v4.1-flash-1214", "B", "catalog"),
        ("kimi-k3.2-flash", "C", "catalog"),
        ("gemini-4-neon", "A", "override"),
        ("chatgpt-dot", "S", "routing_default"),
        ("minimax-m4", "B", "routing_override"),
        ("minimax-m3", "U", "routing_default"),
        ("grok-4-6", "C", "pattern"),
        ("step-5", "U", "unknown"),
        ("qwen3-max", "U", "reserved"),
        ("gpt-6.2-astra", "S", "catalog"),
    ] {
        let row = first.models.iter().find(|m| m.model_id == id).unwrap();
        assert_eq!((row.tier.as_str(), row.source.as_str()), (tier, source));
    }
    let row = ModelTierRow {
        model_id: "example".into(),
        version: "new".into(),
        tier: "B".into(),
        aliases: vec!["example-alias".into()],
        source: "override".into(),
    };
    let added = repo.put_model_tier("admin", &row).await.unwrap();
    assert_eq!(added.audit.len(), 1);
    assert_eq!(added.audit[0].actor, "admin");
    let mut row = row;
    row.version = added.models.last().unwrap().version.clone();
    assert_eq!(added.models.last(), Some(&row));
    // Cross-model alias/ID conflicts must leave both tier and aliases intact.
    for bad in [
        ModelTierRow {
            aliases: vec!["private-model".into()],
            ..row.clone()
        },
        ModelTierRow {
            model_id: "example-alias".into(),
            ..row.clone()
        },
        ModelTierRow {
            tier: "S".into(),
            aliases: vec!["gemini-neon".into()],
            ..row.clone()
        },
        ModelTierRow {
            tier: "C".into(),
            aliases: vec!["minimax-m4".into()],
            ..row.clone()
        },
    ] {
        assert!(matches!(
            repo.put_model_tier("admin", &bad).await,
            Err(DataError::Conflict(_))
        ));
    }
    // Fail after the edit and audit, while assembling the new snapshot.
    sqlx::query("ALTER TABLE pm_model_rules RENAME TO hidden_rules")
        .execute(pool.pool())
        .await
        .unwrap();
    assert!(repo
        .delete_model_tier("owner", "example", &row.version)
        .await
        .is_err());
    sqlx::query("ALTER TABLE hidden_rules RENAME TO pm_model_rules")
        .execute(pool.pool())
        .await
        .unwrap();
    let restart = PgRepositories::new(pool.clone());
    assert_eq!(
        restart
            .init_model_tiers(&duplicate, &BTreeMap::new())
            .await
            .unwrap(),
        added
    );
    let mut deleted = restart
        .delete_model_tier("owner", "example", &row.version)
        .await
        .unwrap();
    let recent = std::mem::take(&mut deleted.audit);
    assert_eq!(deleted, first);
    assert_eq!(&recent[1..], added.audit);
    assert_eq!(recent[0].actor, "owner");
    assert_eq!(recent[0].action, "delete");
    assert_eq!(recent[0].aliases, row.aliases);
    assert!(matches!(
        restart
            .delete_model_tier("owner", "example", &row.version)
            .await,
        Err(DataError::Conflict(_))
    ));
    let audit: Vec<(String, String)> = sqlx::query_as(
        "SELECT actor,action FROM pm_model_audit
         WHERE model_id='example' AND changed_at IS NOT NULL ORDER BY id",
    )
    .fetch_all(pool.pool())
    .await
    .unwrap();
    assert_eq!(audit, [rule("admin", "put"), rule("owner", "delete")]);
    // Cross a decimal digit boundary, with identical timestamps and nullable tiers.
    sqlx::query(
        "INSERT INTO pm_model_audit(actor,changed_at,action,model_id,aliases)
         SELECT 'admin',to_timestamp(1700000000.75),'put','test-' || i,'{}'
         FROM generate_series(1,22) i ORDER BY i",
    )
    .execute(pool.pool())
    .await
    .unwrap();
    let reloaded = restart
        .init_model_tiers(&[], &BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(reloaded.audit.len(), 20);
    for (index, event) in reloaded.audit.iter().enumerate() {
        assert_eq!(event.model_id, format!("test-{}", 22 - index));
        assert_eq!(event.changed_at, 1700000000);
        assert_eq!(event.tier, None);
    }
    assert!(!sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT FROM pm_model_names WHERE name='example-alias')"
    )
    .fetch_one(pool.pool())
    .await
    .unwrap());
    sqlx::query("DELETE FROM pm_model_names")
        .execute(pool.pool())
        .await
        .unwrap();
    apply_schema_migrations(pool, bundle, 2001.).await.unwrap();
    assert!(repo
        .init_model_tiers(&global, &members)
        .await
        .unwrap()
        .models
        .is_empty());
}
