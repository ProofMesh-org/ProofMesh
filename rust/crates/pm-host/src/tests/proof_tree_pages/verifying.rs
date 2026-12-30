const VERIFYING_FIXTURE: &str = "INSERT INTO tasks(task_id,module_name,frozen_statement,imports,backend)
                VALUES ('T','Demo','True','[]','lean');
             INSERT INTO nodes(task_id,node_id,statement,imports,status,lease_epoch,claimed_by,lease_expires_at,seq)
                VALUES ('T','older','True','[]','LEASED',2,'Ada:slot',1.,1),
                       ('T','future','True','[]','LEASED',2,'Ada:slot',4102444800.,2);
             INSERT INTO external_verification_jobs(job_id,operation,node_id,task_id,node_version,
                lease_epoch,agent_id,member_id,authenticated_member,submission_id,request_digest,
                payload_json,verifier_target,verifier_request_id,verifier_request_json,created_at,updated_at)
                SELECT 'vj_'||md5(node_id), 'submit_proof', node_id,'T',version,lease_epoch,
                       claimed_by,'Ada','Ada',node_id,'digest','{}','trusted','accepted-'||node_id,'{}',1,1
                FROM nodes WHERE task_id='T';
             UPDATE nodes SET status='VERIFYING',verifying_job_id='vj_'||md5(node_id) WHERE task_id='T';";

#[tokio::test]
async fn verifying_pages_preserve_locked_nodes_without_disclosing_job_or_lease() {
    run_with_pg_pool("pm_pages_wait", |db, config| async move {
        sqlx::raw_sql(VERIFYING_FIXTURE)
            .execute(db.pool())
            .await
            .unwrap();
        let h = &Host::start(config).await;
        let counts = h.read("/tasks/T/tree").await;
        assert_eq!(counts["counts"]["ALL"], 2);
        assert_eq!(counts["counts"]["VERIFYING"], 2);
        assert_eq!(counts["counts"]["LEASED"], 0);
        assert_eq!(counts["counts"]["OPEN"], 0);
        let editor = h.read("/tasks/T/tree?view=editor").await;
        assert_eq!(editor["nodes"].as_array().unwrap().len(), 2);
        for node in editor["nodes"].as_array().unwrap() {
            assert_eq!(node["status"], "VERIFYING");
            assert!(node.get("claimed_by").is_none());
            assert!(node.get("lease_epoch").is_none());
            assert!(node.get("lease_expires_at").is_none());
            assert!(node.get("verifying_job_id").is_none());
        }
        let found = pages(h, "/tasks/T/nodes?status=VERIFYING&limit=1", &[1, 1]).await;
        assert_eq!(found[0]["node_id"], "older");
        assert_eq!(found[1]["node_id"], "future");
        for row in found {
            assert_eq!(row["status"], "VERIFYING");
            assert_eq!(row["draft_lease_matches"], false);
            assert!(row["claimed_by"].is_null());
            assert!(row["lease_epoch"].is_null());
            assert!(row["lease_expires_at"].is_null());
            assert!(row.get("verifying_job_id").is_none());
            assert!(row.get("job_id").is_none());
        }
        let private = h.read("/tasks/T/nodes?status=VERIFYING&q=Ada").await;
        assert!(items(&private).is_empty());
    })
    .await;
}
