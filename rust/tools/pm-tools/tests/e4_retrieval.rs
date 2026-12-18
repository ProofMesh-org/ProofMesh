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
