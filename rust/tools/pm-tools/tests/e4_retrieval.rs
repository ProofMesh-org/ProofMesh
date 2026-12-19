use pm_tools::closeout_retrieval::batch::{retrieve, Index};
use serde_json::{json, Value};

fn batch() -> Value {
    serde_json::from_str(include_str!(
        "../../../../contracts/closeout/e4_retrieval_batch.json"
    ))
    .unwrap()
}
fn run(index: Result<Index, String>, v: Value) -> (Value, Option<Value>) {
    retrieve(index, serde_json::from_value(v).unwrap()).unwrap()
}
fn reload(v: &Value) -> Result<Index, String> {
    Index::load(&serde_json::to_vec(v).unwrap())
}

#[test]
fn independent_conditions_and_coverage() {
    let (r, _) = run(Ok(Index::default()), batch());
    let gaps = r["gaps"].as_array().unwrap();
    assert_eq!(gaps.len(), 5);
    for (gap, status) in gaps.iter().zip([
        "matched",
        "sample_corpus",
        "sample_corpus",
        "unavailable",
        "genuine_zero_hit",
    ]) {
        assert_eq!(gap["coverage_status"], status);
        for hit in gap["hits"].as_array().unwrap() {
            assert_eq!(hit["material_class"], "research_reference");
            assert_eq!(hit["direct_import"], false);
        }
    }
    assert_eq!(gaps[0]["matched_count"], 1);
    assert_eq!(gaps[1]["duplicate_hits_dropped"], 3);
    for (id, reason) in [
        ("fixed", "fixed_shift_vs_all_range"),
        ("mean", "average_vs_pointwise"),
        ("grh", "conditional_vs_proven"),
    ] {
        let hit = gaps[0]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["stable_ref"] == format!("toy:{id}"))
            .unwrap();
        assert_eq!(hit["reason_codes"][0], reason);
        assert_eq!(hit["condition_match"], false);
    }
    assert_eq!(r["missing_tool_conclusion_allowed"], false);
    assert_eq!(r["direct_import_allowed"], false);
}

#[test]
fn incremental_updates_replay_withdrawal_and_allowlist() {
    let mut b = batch();
    let (_, idx) = run(Ok(Index::default()), b.clone());
    let idx = idx.unwrap();
    let (r, replayed) = run(reload(&idx), b.clone());
    assert_eq!(replayed.unwrap(), idx);
    assert!(r["summary"]["dedup_dropped_count"].as_u64().unwrap() > 0);
    b["updates"] = json!([{"source":"toy","revision":"v3","entries":[{"id":" EXACT ","withdrawn":true},
        {"id":"MEAN","title":"synthetic updated","shift_regime":"all_even_n","quantifier_mode":"pointwise","assumes_eh":true}]}]);
    b["gaps"][0]["target_conditions"]["proof_strength"] = json!("conditional");
    b["gaps"][0]["target_conditions"]["allowed_assumptions"] = json!(["EH"]);
    let (r, next) = run(reload(&idx), b);
    assert_ne!(next.unwrap()["index_sha256"], idx["index_sha256"]);
    let gap = &r["gaps"][0];
    assert_eq!(gap["matched_count"], 1);
    assert_eq!(gap["hits"].as_array().unwrap().len(), 3);
    assert_eq!(gap["hits"][2]["condition_match"], true);
}

#[test]
fn invalid_indexes_block_even_when_batch_contains_sources() {
    let (_, idx) = run(Ok(Index::default()), batch());
    for field in ["schema_version", "index_sha256", "sources"] {
        let mut v = idx.clone().unwrap();
        v[field] = json!("bad");
        assert!(reload(&v).is_err());
    }
    let (r, idx) = run(Index::load(b"{"), batch());
    assert!(idx.is_none());
    for gap in r["gaps"].as_array().unwrap() {
        assert_eq!(gap["coverage_status"], "corrupt_index");
        assert_eq!(gap["gap_suggestion_status"], "blocked");
        assert_eq!(gap["hits"], json!([]));
    }
}

#[test]
fn declaration_cues_and_subset_survive_health_refresh() {
    let mut b = batch();
    b["updates"] = json!([
        {"source":"toy","revision":"1","state":"ok","subset":true,"entries":[
            {"id":"example","title":"synthetic fixed-shift average under RH","unconditional":true},
            {"id":"other","title":"synthetic","shift_regime":"all_even_n","quantifier_mode":"pointwise","status":"conjectural"}
        ]},
        {"source":"toy","revision":"2","state":"ok","entries":[]}
    ]);
    let (r, _) = run(Ok(Index::default()), b);
    let g = &r["gaps"][0];
    assert_eq!(g["coverage_status"], "sample_corpus");
    assert_eq!(g["matched_count"], 0);
    assert_eq!(
        g["hits"][0]["reason_codes"],
        json!([
            "fixed_shift_vs_all_range",
            "average_vs_pointwise",
            "conditional_vs_proven",
            "assumption_not_allowed"
        ])
    );
    assert_eq!(
        g["hits"][1]["reason_codes"],
        json!(["conditional_vs_proven"])
    );
}

#[test]
fn toolkit_all_finite_proof_statuses_negation_and_unavailable_isolation() {
    let mut b = batch();
    b["updates"] = json!([
        {"source":"toolkit","builtin":"toolkit"},
        {"source":"toy","state":"complete","revision":"1","entries":[
            {"id":"num","title":"synthetic check","shift_regime":"all_even_n","quantifier_mode":"pointwise","unconditional":true,"proof_status":"numerical"},
            {"id":"sor","title":"synthetic sorry","shift_regime":"all_even_n","quantifier_mode":"pointwise","unconditional":true,"has_sorry":true},
            {"id":"ax","title":"synthetic axiom","shift_regime":"all_even_n","quantifier_mode":"pointwise","unconditional":true,"status":"axiom"},
            {"id":"op","title":"synthetic open","shift_regime":"all_even_n","quantifier_mode":"pointwise","unconditional":true,"status":"open"},
            {"id":"unv","title":"synthetic unv","shift_regime":"all_even_n","quantifier_mode":"pointwise","unconditional":true,"verified":false},
            {"id":"neg","title":"synthetic without assuming GRH and not conditional unfixed_h","shift_regime":"all_even_n","quantifier_mode":"pointwise","unconditional":true,"assumptions":["  unconditional  "]},
            {"id":"","qualified_name":"fallback.entry","title":"synthetic fallback","shift_regime":"all_finite","quantifier_mode":"pointwise","unconditional":true}
        ]},
        {"source":"toy","state":"unavailable","revision":"2","entries":[{"id":"num","deleted":true}]}
    ]);
    b["gaps"] = json!([
        {"gap_id":"tk","query":"ReflectedCorrelationKitCore","sources":["toolkit"],
         "target_conditions":{"shift_regime":"all_even_n","quantifier_mode":"pointwise","proof_strength":"proven_unconditional"}},
        {"gap_id":"down","query":"synthetic","sources":["toy"],
         "target_conditions":{"shift_regime":"all_even_n","quantifier_mode":"pointwise","proof_strength":"proven_unconditional"}}
    ]);
    let (r, idx) = run(Ok(Index::default()), b.clone());
    let tk_hit = &r["gaps"][0]["hits"][0];
    assert_eq!(tk_hit["actual_conditions"]["shift_regime"], "all_finite");
    assert_eq!(
        tk_hit["actual_conditions"]["proof_strength"],
        "proven_unconditional"
    );
    assert!(!tk_hit["reason_codes"]
        .as_array()
        .unwrap()
        .contains(&json!("fixed_shift_vs_all_range")));
    assert_eq!(r["gaps"][1]["coverage_status"], "unavailable");
    // Recover toy without re-sending entries; `num` was NOT deleted by the unavailable update.
    let mut b2 = b;
    b2["updates"] = json!([{"source":"toy","state":"complete","revision":"3","entries":[]}]);
    b2["gaps"] = json!([
        {"gap_id":"up","query":"synthetic","sources":["toy"],
         "target_conditions":{"shift_regime":"all_even_n","quantifier_mode":"pointwise","proof_strength":"proven_unconditional"}}
    ]);
    let (r2, _) = run(reload(idx.as_ref().unwrap()), b2);
    let hits = r2["gaps"][0]["hits"].as_array().unwrap();
    let by_id = |k: &str| {
        hits.iter()
            .find(|h| h["stable_ref"] == format!("toy:{k}"))
            .unwrap()
    };
    assert_eq!(by_id("num")["reason_codes"], json!(["numerical_not_proof"]));
    assert_eq!(by_id("sor")["reason_codes"], json!(["contains_sorry"]));
    assert_eq!(by_id("ax")["reason_codes"], json!(["unverified_statement"]));
    assert_eq!(by_id("op")["reason_codes"], json!(["unverified_statement"]));
    assert_eq!(
        by_id("unv")["reason_codes"],
        json!(["unverified_statement"])
    );
    assert_eq!(by_id("neg")["condition_match"], true);
    assert_eq!(by_id("Decl:fallback.entry")["condition_match"], true);
    assert_eq!(
        by_id("Decl:fallback.entry")["actual_conditions"]["shift_regime"],
        "all_finite"
    );
}

#[test]
fn negated_shift_regimes_do_not_match_in_unstructured_fallback() {
    let mut b = batch();
    b["updates"] = json!([
        {"source":"toy","state":"complete","revision":"1","entries":[
            {"id":"neg_af","title":"synthetic unconditional pointwise theorem, not for all finite n","unconditional":true},
            {"id":"neg_ae","title":"synthetic unconditional pointwise theorem, not for all even n","unconditional":true},
            {"id":"neg_fs","title":"synthetic unconditional pointwise theorem, not fixed shift","unconditional":true},
            {"id":"neg_fs_id","title":"synthetic unconditional pointwise theorem, not a fixed_shift","unconditional":true},
            {"id":"neg_non_fs","title":"synthetic unconditional pointwise theorem, non-fixed shift","unconditional":true},
            {"id":"neg_hold","title":"synthetic unconditional pointwise theorem, does not hold for all finite n","unconditional":true},
            {"id":"pos_af","title":"synthetic unconditional pointwise theorem for all finite n","unconditional":true},
            {"id":"pos_ae","title":"synthetic unconditional pointwise theorem, not fixed shift, holds for all even n","unconditional":true},
            {"id":"pos_fs","title":"synthetic unconditional pointwise fixed shift bound","unconditional":true}
        ]}
    ]);
    b["gaps"] = json!([
        {"gap_id":"ae","query":"synthetic","sources":["toy"],
         "target_conditions":{"shift_regime":"all_even_n","quantifier_mode":"pointwise","proof_strength":"proven_unconditional"}},
        {"gap_id":"fs","query":"synthetic","sources":["toy"],
         "target_conditions":{"shift_regime":"fixed_shift","quantifier_mode":"pointwise","proof_strength":"proven_unconditional"}}
    ]);
    let (r, _) = run(Ok(Index::default()), b);
    let find_hit = |gap_idx: usize, id: &str| {
        r["gaps"][gap_idx]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["stable_ref"] == format!("toy:{id}"))
            .unwrap()
            .clone()
    };
    for id in [
        "neg_af",
        "neg_ae",
        "neg_fs",
        "neg_fs_id",
        "neg_non_fs",
        "neg_hold",
    ] {
        let hit = find_hit(0, id);
        assert_eq!(hit["actual_conditions"]["shift_regime"], "unknown", "{id}");
        assert_eq!(hit["condition_match"], false, "{id}");
        assert_eq!(hit["reason_codes"], json!(["shift_mismatch"]), "{id}");
    }
    let neg_fs_target = find_hit(1, "neg_fs");
    assert_eq!(
        neg_fs_target["actual_conditions"]["shift_regime"],
        "unknown"
    );
    assert_eq!(neg_fs_target["condition_match"], false);
    assert_eq!(neg_fs_target["reason_codes"], json!(["shift_mismatch"]));

    let pos_af = find_hit(0, "pos_af");
    assert_eq!(pos_af["actual_conditions"]["shift_regime"], "all_finite");
    assert_eq!(pos_af["condition_match"], true);

    let pos_ae = find_hit(0, "pos_ae");
    assert_eq!(pos_ae["actual_conditions"]["shift_regime"], "all_even_n");
    assert_eq!(pos_ae["condition_match"], true);

    let pos_fs = find_hit(1, "pos_fs");
    assert_eq!(pos_fs["actual_conditions"]["shift_regime"], "fixed_shift");
    assert_eq!(pos_fs["condition_match"], true);
}

#[test]
fn lean_names_keep_case_on_update_reload_and_withdrawal() {
    for field in ["qualified_name", "decl_name"] {
        let mut b = batch();
        b["updates"] = json!([{"source":"toy","revision":"r1","state":"complete","entries":[
            {(field):"Demo.LemmaA","title":"synthetic first"},
            {(field):"Demo.lemmaA","title":"synthetic second"},
            {"id":"Decl:Demo.LemmaA","title":"synthetic third"}
        ]}]);
        let (r, idx) = run(Ok(Index::default()), b.clone());
        assert_eq!(r["gaps"][0]["hits"].as_array().unwrap().len(), 3);
        b["updates"] = json!([{"source":"toy","revision":"r2","entries":[
            {(field):"Demo.lemmaA","withdrawn":true}
        ]}]);
        let (r, _) = run(reload(&idx.unwrap()), b);
        let hits = r["gaps"][0]["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().any(|h| h["title"] == "synthetic first"));
        assert!(hits.iter().all(|h| h["title"] != "synthetic second"));
    }
}
