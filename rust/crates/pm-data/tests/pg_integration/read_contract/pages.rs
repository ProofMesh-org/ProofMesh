use super::*;

pub(super) async fn check_note_pages(pool: &PgPoolHandle, repo: &PgRepositories) {
    assert_eq!(
        repo.list_task_notes("t", 2, None, None, None)
            .await
            .unwrap()
            .1,
        0
    );
    sqlx::query("INSERT INTO task_notes(task_id,node_id,author_member,author_role,kind,authority,content,created_at)
        VALUES ('t',NULL,'a','prover','question','peer','first',1),
               ('t','root','a','prover','proof_idea','peer','second',2),
               ('t','root','a','prover','proof_idea','peer','third',3),
               ('t','done','a','planner','planner_broadcast','authoritative','fourth',4)")
        .execute(pool.pool()).await.unwrap();
    let (page, latest) = repo
        .list_task_notes("t", 2, None, None, None)
        .await
        .unwrap();
    assert_eq!((&*page[0].content, &*page[1].content), ("third", "fourth"));
    assert_eq!(latest, page[1].note_id);
    let (page, high) = repo
        .list_task_notes("t", 1, Some(0), Some("proof_idea"), Some("root"))
        .await
        .unwrap();
    assert_eq!(page[0].content, "second");
    assert_eq!(high, latest);
    let (rest, _) = repo
        .list_task_notes("t", 2, Some(page[0].note_id), None, Some("root"))
        .await
        .unwrap();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].content, "third");
    let (empty, high) = repo
        .list_task_notes("t", 1, Some(latest), None, None)
        .await
        .unwrap();
    assert!(empty.is_empty());
    assert_eq!(high, latest);
    assert_eq!(
        repo.note_node_task("root").await.unwrap().as_deref(),
        Some("t")
    );
    assert_eq!(repo.note_node_task("absent").await.unwrap(), None);
}

pub(super) async fn check_summary_activity(pool: &PgPoolHandle, repo: &PgRepositories) {
    let all = TaskListFilter::default();
    let before = repo.task_summaries(100., &all).await.unwrap();
    let mut writer = pool.begin_read_write().await.unwrap();
    for statement in [
        r#"INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend,owner_planner,co_planners)
            VALUES ('notes','N','True','[]','lean','other','[]'),
                   ('plans','P','True','[]','lean','other','[]'),
                   ('jobs','J','True','[]','lean','other','["co"]'),
                   ('empty','E','True','[]','lean','co','[]'),
                   ('dispatch','D','True','[]','lean','other','[]')"#,
        "INSERT INTO nodes(task_id,node_id,status,statement,imports)
            VALUES ('dispatch','removed','PRUNED','True','[]'),
                   ('plans','target','OPEN','True','[]'),
                   ('jobs','parent','VERIFIED','True','[]'),
                   ('jobs','child','OPEN','True','[]')",
        "INSERT INTO node_edges(task_id,parent_id,child_id) VALUES ('jobs','parent','child')",
        "INSERT INTO dispatch_events(node_id,actor,paused,category,reason,created_at)
            VALUES ('removed','member',1,'normal','',94)",
        "INSERT INTO task_notes(task_id,author_member,author_role,kind,authority,content,created_at)
            VALUES ('notes','a','prover','question','peer','first',96),
                   ('notes','a','prover','question','peer','second',95),
                   ('jobs','a','prover','question','peer','older',97),
                   ('t','a','prover','question','peer','tie',92)",
        "INSERT INTO replan_proposals(proposal_id,task_id,target_node_id,proposer_member,status,
                child_specs,glue_proof,rationale,target_version,created_at)
            VALUES ('plan1','plans','target','a','PENDING','[]','trivial','split',1,93),
                   ('plan2','plans','target','b','PENDING','[]','trivial','split',1,97),
                   ('plan3','plans','target','c','REJECTED','[]','trivial','split',1,99)",
        "INSERT INTO external_verification_jobs(job_id,operation,node_id,task_id,node_version,
                lease_epoch,agent_id,member_id,submission_id,request_digest,payload_json,verifier_target,
                verifier_request_id,verifier_request_json,status,pending,created_at,updated_at)
            VALUES ('vj_'||repeat('a',32),'submit_proof','child','jobs',1,1,'a','m','s1','d','{}',
                    'trusted','r1','{}','DONE',false,10,98),
                   ('vj_'||repeat('b',32),'submit_proof','child','jobs',1,1,'a','m','s2','d','{}',
                    'trusted','r2','{}','QUEUED',true,20,93)",
    ] {
        sqlx::query(statement).execute(&mut *writer).await.unwrap();
    }
    assert_eq!(repo.task_summaries(100., &all).await.unwrap(), before);
    writer.commit().await.unwrap();

    let rows = repo.task_summaries(100., &all).await.unwrap();
    let actual: Vec<_> = rows
        .iter()
        .map(|r| {
            (
                r.task_id.as_str(),
                r.recent_activity_at,
                r.pending_replan_proposals,
                r.total_leaves,
            )
        })
        .collect();
    assert_eq!(
        actual,
        [
            ("dispatch", Some(94.), 0, 0),
            ("empty", None, 0, 0),
            ("jobs", Some(98.), 0, 1),
            ("notes", Some(96.), 0, 0),
            ("plans", Some(99.), 2, 1),
            ("t", Some(92.), 1, 4),
        ]
    );
    assert_eq!(rows[5], before[0]);
    let managed = TaskListFilter {
        managed_member: Some("co".into()),
    };
    assert_eq!(
        repo.task_summaries(100., &managed).await.unwrap(),
        [rows[1].clone(), rows[2].clone(), rows[5].clone()]
    );
}

pub(super) async fn check_failure_pages(pool: &PgPoolHandle, repo: &PgRepositories) {
    // The existing fixture includes closed and leased nodes. Add repeated strategies,
    // two retained versions of a pruned node and a newer row from another task.
    for statement in [
        "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
         VALUES ('other','Other','True','[]','lean')",
        "INSERT INTO nodes(task_id,node_id,status,statement,imports)
         VALUES ('other','foreignNode','OPEN','True','[]')",
        "UPDATE nodes SET version = 2 WHERE node_id = 'pruned'",
        "INSERT INTO negative_cache(id,node_id,version,failure_class,strategy_fingerprint,
             tried_approach,lean_error_digest,verifiable_fact,recommended_action,
             model_family,compiler_fact,compiler_digest,count_counterexample)
         SELECT id,node_id,version,class,fp,'try','','','','','','','{}'
         FROM (VALUES (7,'pruned',1,'LOCAL_STUCK','a%_b'), (8,'pruned',1,'LOCAL_STUCK','a%_b'),
              (9,'pruned',2,'LOCAL_STUCK','aXXb'), (10,'pruned',1,'TACTIC_TIMEOUT','a%_b'),
              (11,'foreignNode',1,'LOCAL_STUCK','a%_b')) AS f(id,node_id,version,class,fp)",
    ] {
        sqlx::query(statement).execute(pool.pool()).await.unwrap();
    }
    let mut query = ListFailureHistoryQuery {
        task_id: "t".into(),
        limit: 2,
        ..Default::default()
    };
    let page = repo.list_failure_history(&query, 100.).await.unwrap();
    let ids = |page: &pm_domain::FailureHistoryPage| {
        page.entries
            .iter()
            .map(|entry| entry.record.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&page), [10, 9, 8]);
    assert_eq!(page.entries[0].current_version, 2);
    assert_eq!(page.entries[0].record.version, 1);
    assert_eq!(
        page.failures,
        repo.task_failure_history("t", 100.).await.unwrap()
    );
    query.node_id = Some("pruned".into());
    query.version = Some(1);
    query.strategy_fingerprint = Some("a%_b".into());
    query.failure_class = Some("LOCAL_STUCK".into());
    let page = repo.list_failure_history(&query, 100.).await.unwrap();
    assert_eq!(ids(&page), [8, 7]);
    query.before_id = Some(8);
    assert_eq!(
        ids(&repo.list_failure_history(&query, 100.).await.unwrap()),
        [7]
    );
    query.version = Some(i64::MAX);
    assert!(repo
        .list_failure_history(&query, 100.)
        .await
        .unwrap()
        .entries
        .is_empty());
    query.node_id = Some("foreignNode".into());
    assert!(matches!(
        repo.list_failure_history(&query, 100.).await,
        Err(DataError::Conflict(_))
    ));
    query.node_id = Some("missing".into());
    assert!(matches!(
        repo.list_failure_history(&query, 100.).await,
        Err(DataError::NotFound(_))
    ));
    query.task_id = "absent".into();
    query.node_id = None;
    assert!(matches!(
        repo.list_failure_history(&query, 100.).await,
        Err(DataError::NotFound(_))
    ));
}
