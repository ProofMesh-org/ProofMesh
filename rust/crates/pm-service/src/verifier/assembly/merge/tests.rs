use super::*;

fn fixture() -> MergeTask {
    serde_json::from_value(serde_json::json!({
        "task_id":"L-demo","module_name":"Demo","merge_version":1,
        "imports":[],"allowed_imports":[],"shared_prelude":"",
        "frozen_statement":"theorem demo (n : Nat) : n = n",
        "nodes":[{"id":"root","seq":1,"root":true,"statement":"theorem demo (n : Nat) : n = n",
        "imports":[],"deps":[],"children":[],"decomposed":false,"helpers":"","body":"by rfl"}]
    }))
    .unwrap()
}

#[test]
fn single_leaf_keeps_binders_and_audits_the_closed_type() {
    let assembled = assemble_task(&fixture()).unwrap();
    assert_eq!(assembled.signature, "theorem demo : (∀ (n : Nat), (n = n))");
    assert!(assembled.source.contains("theorem goal (n : Nat) : n = n"));
    assert!(assembled
        .source
        .contains("example : proofMeshRootFrozenContract := @demo"));
}

#[test]
fn closure_single_leaf_exports_root_without_dependencies() {
    let mut task = fixture();
    task.nodes[0].version = 1;
    task.nodes[0].verification_run = Some(1);
    let assembled = assemble_closure(&task, "lean-v4", "manifest", "revision").unwrap();
    let doc: serde_json::Value = serde_json::from_str(&assembled.source).unwrap();
    let modules = doc["modules"].as_array().unwrap();
    assert_eq!(modules.len(), 1);
    assert_eq!(modules[0]["name"], "PmClosureN1");
    assert_eq!(modules[0]["dependencies"], serde_json::json!([]));
    let source = modules[0]["source"].as_str().unwrap();
    assert!(source.contains("theorem conditional (n : Nat) : n = n"));
    assert!(source.contains("theorem closureResult : (∀ (n : Nat), (n = n)) := @conditional"));
    assert_eq!(assembled.signature, "theorem demo : (∀ (n : Nat), (n = n))");
    assert_eq!(doc["signature"], assembled.signature);
    assert_eq!(doc["consumer"], "import PmClosureN1\ntheorem demo : (∀ (n : Nat), (n = n)) := by\n  exact @PmClosureN1.closureResult\n");
}

#[test]
fn closure_capacity_counts_the_shared_module_but_not_the_consumer() {
    let mut task = fixture();
    task.nodes[0].version = 1;
    task.nodes[0].verification_run = Some(1);
    let mut leaf = task.nodes[0].clone();
    leaf.root = false;
    task.nodes[0].decomposed = true;
    task.nodes[0].body = Some("by exact @child2".into());
    for seq in 2..=256 {
        leaf.id = format!("child{seq}");
        leaf.seq = seq;
        leaf.verification_run = Some(seq);
        task.nodes[0].children.push(leaf.id.clone());
        task.nodes.push(leaf.clone());
    }
    let assemble = |task: &MergeTask| assemble_closure(task, "lean-v4", "manifest", "revision");
    let plan = assemble(&task).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&plan.source).unwrap();
    assert_eq!(doc["modules"].as_array().unwrap().len(), 256);

    // The independent single-file check still fits. Counting the shared
    // prelude as a 257th overlay must not silently drop it from the plan.
    task.shared_prelude = "def commonValue : Nat := 0".into();
    assert!(assemble_task(&task).unwrap().source.len() < MAX_MERGED_SOURCE_BYTES);
    assert!(matches!(
        assemble(&task),
        Err(DomainError::BadRequest(message)) if message == "closure exceeds overlay capacity"
    ));
    task.nodes.pop();
    task.nodes[0].children.pop();
    let plan = assemble(&task).unwrap();
    let doc: serde_json::Value = serde_json::from_str(&plan.source).unwrap();
    assert_eq!(doc["modules"].as_array().unwrap().len(), 256);
    assert_eq!(doc["modules"][0]["name"], "PmClosureShared");
}

#[test]
fn both_assemblers_reject_inconsistent_decomposition() {
    let mut task = fixture();
    task.nodes[0].version = 1;
    task.nodes[0].verification_run = Some(1);
    task.nodes[0].decomposed = true;
    let assert_decomposition_error = |task: &MergeTask| {
        for result in [
            assemble_task(task),
            assemble_closure(task, "lean-v4", "manifest", "revision"),
        ] {
            assert!(matches!(result, Err(DomainError::BadRequest(ref message))
                if message.contains("inconsistent decomposition")));
        }
    };
    assert_decomposition_error(&task);

    let mut child = task.nodes[0].clone();
    child.id = "child".into();
    child.root = false;
    child.decomposed = false;
    child.seq = 2;
    child.verification_run = Some(2);
    child.statement = "theorem helper (n : Nat) : n = n".into();
    task.nodes[0].children.push(child.id.clone());
    task.nodes[0].body = Some("by exact @child".into());
    task.nodes.push(child);
    assemble_task(&task).unwrap();
    assemble_closure(&task, "lean-v4", "manifest", "revision").unwrap();

    task.nodes[0].decomposed = false;
    assert_decomposition_error(&task);
}

#[test]
fn spdx_notice_survives_leaf_and_merged_assembly_without_changing_signatures() {
    const NOTICE: &str = "-- SPDX-License-Identifier: Apache-2.0";
    let mut task = fixture();
    let ctx = LeafVerificationContext {
        node_id: task.nodes[0].id.clone(),
        task_id: task.task_id.clone(),
        statement: task.frozen_statement.clone(),
        module_name: task.module_name.clone(),
        backend: "lean".into(),
        ..Default::default()
    };
    let body = format!("{NOTICE}\nby rfl");
    let plain_leaf = assemble_leaf_obligation(&ctx, "by rfl", "", None).unwrap();
    let marked_leaf = assemble_leaf_obligation(&ctx, &body, "", None).unwrap();
    let plain_task = assemble_task(&task).unwrap();
    task.nodes[0].body = Some(body);
    let marked_task = assemble_task(&task).unwrap();

    for (plain, marked) in [(plain_leaf, marked_leaf), (plain_task, marked_task)] {
        assert_eq!(marked.signature, plain.signature);
        assert_eq!(marked.source.matches(NOTICE).count(), 1);
        assert!(marked.source.contains(&format!("  {NOTICE}\n  by rfl")));
        assert_ne!(marked.content_sha256, plain.content_sha256);
    }
}

#[test]
fn merged_source_limit_accepts_exact_utf8_size_and_rejects_one_more_byte() {
    let mut task = fixture();
    let available = MAX_MERGED_SOURCE_BYTES - assemble_task(&task).unwrap().source.len();
    // A helper adds its own newline. Pad a single comment to avoid changing the theorem.
    let mut helpers = String::from("-- λ");
    helpers.push_str(&"x".repeat(available - helpers.len() - 1));
    task.nodes[0].helpers = helpers;
    assert_eq!(assemble_task(&task).unwrap().source.len(), 2 * 1024 * 1024);
    task.nodes[0].helpers.push('x');
    assert!(assemble_task(&task)
        .unwrap_err()
        .to_string()
        .contains("merged proof exceeds 2 MiB"));
}

#[test]
fn legacy_helper_does_not_hide_later_single_file_overflow() {
    let mut task = fixture();
    let mut child = task.nodes[0].clone();
    child.root = false;
    child.id = "child".into();
    child.seq = 2;
    child.helpers = "private theorem localFact : True := by trivial".into();
    task.nodes[0].children.push(child.id.clone());
    task.nodes[0].decomposed = true;
    task.nodes[0].body = Some("by exact child".into());
    task.nodes.push(child);
    let error = assemble_task(&task).unwrap_err().to_string();
    assert!(error.contains("`private`"));

    // The first node fits. Only rendering the parent crosses the limit.
    let padding = format!("-- {}", "中".repeat(350_000));
    task.nodes[1].helpers.push('\n');
    task.nodes[1].helpers.push_str(&padding);
    task.nodes[0].helpers = padding;
    assert_eq!(
        assemble_task(&task).unwrap_err().to_string(),
        MERGED_PROOF_TOO_LARGE
    );

    // A fragment forbidden in both formats still fails closed.
    task.nodes[1].helpers.push_str("\nexport Nat (succ)");
    assert_eq!(assemble_task(&task).unwrap_err().to_string(), error);
}

#[test]
fn invalid_graph_or_frozen_contract_never_reaches_verifier() {
    let mut t = fixture();
    t.nodes[0].deps.push("absent".into());
    assert!(assemble_task(&t).is_err());
    t.nodes[0].deps[0] = "root".into();
    assert!(assemble_task(&t).is_err());
    t.nodes[0].deps.clear();
    t.frozen_statement = "False".into();
    assert!(assemble_task(&t).is_err());
}

#[test]
fn root_statement_normalization_tolerates_crlf_and_comments_and_implicit_binders() {
    let task: MergeTask = serde_json::from_value(serde_json::json!({
        "task_id": "L-implicit",
        "module_name": "Conjectures.Demo.Implicit",
        "merge_version": 1,
        "imports": [],
        "allowed_imports": [],
        "shared_prelude": "",
        "frozen_statement": "theorem demo (k : Nat) : k = k",
        "nodes": [
            {
                "id": "root",
                "seq": 1,
                "root": true,
                "statement": "theorem demo (k : Nat) : k = k -- trailing comment\r\n",
                "imports": [],
                "deps": [],
                "children": ["leaf"],
                "decomposed": true,
                "helpers": "",
                "body": "by intro k; exact leaf k"
            },
            {
                "id": "leaf",
                "seq": 2,
                "root": false,
                "statement": "theorem helper {α : Type} [Inhabited α] (x : α) : x = x",
                "imports": [],
                "deps": [],
                "children": [],
                "decomposed": false,
                "helpers": "",
                "body": "by rfl"
            }
        ]
    }))
    .unwrap();
    let assembled = assemble_task(&task).unwrap();
    assert_eq!(assembled.signature, "theorem demo : (∀ (k : Nat), (k = k))");
    assert!(assembled
        .source
        .contains("theorem goal {α : Type} [Inhabited α] (x : α) : x = x :="));
    assert!(assembled
        .source
        .contains("let leaf := @ProofMesh.Node_n2.goal"));
}

#[test]
fn closure_protocol_preserves_parameterized_diamond_and_snapshot() {
    let mut task: MergeTask = serde_json::from_value(serde_json::json!({
        "task_id":"L-closure-diamond","module_name":"diamond","merge_version":7,
        "frozen_statement":"theorem diamond (n : Nat) : n = n",
        "imports":["Init"],"allowed_imports":["Init"],"shared_prelude":"",
        "nodes":[
            {"id":"root","seq":1,"root":true,"statement":"theorem diamond (n : Nat) : n = n","imports":[],"deps":[],"children":["left","right"],"decomposed":true,"helpers":"","body":"by exact @left"},
            {"id":"left","seq":2,"root":false,"statement":"theorem leftResult (n : Nat) : n = n","imports":[],"deps":[],"children":["base"],"decomposed":true,"helpers":"","body":"by exact @base"},
            {"id":"right","seq":3,"root":false,"statement":"theorem rightResult (n : Nat) : n = n","imports":[],"deps":[],"children":["base"],"decomposed":true,"helpers":"","body":"by exact @base"},
            {"id":"base","seq":4,"root":false,"statement":"theorem baseResult (n : Nat) : n = n","imports":[],"deps":[],"children":[],"decomposed":false,"helpers":"","body":"by rfl"}
        ]
    })).unwrap();
    assert!(assemble_closure(&task, "lean-v4", "manifest", "revision").is_err());
    for n in &mut task.nodes {
        n.version = 1;
        n.verification_run = Some(n.seq);
    }
    let assembled = assemble_closure(&task, "lean-v4", "manifest", "revision").unwrap();
    if let Some(path) = std::env::var_os("PM_CLOSURE_EXPORT") {
        std::fs::write(path, &assembled.source).unwrap();
    }
    let doc: serde_json::Value = serde_json::from_str(&assembled.source).unwrap();
    assert_eq!(doc["policy"], "closure-v1");
    assert_eq!(doc["modules"].as_array().unwrap().len(), 4);
    assert_eq!(doc["modules"][3]["name"], "PmClosureN4");
    assert_eq!(
        doc["modules"][3]["dependencies"],
        serde_json::json!(["PmClosureN2", "PmClosureN3"])
    );
    assert!(doc["consumer"]
        .as_str()
        .unwrap()
        .contains("@PmClosureN4.closureResult"));
    assert_eq!(doc["signature"], assembled.signature);
    assert_eq!(doc["snapshot"].as_str().unwrap().len(), 64);
    task.nodes[0].deps.push("left".into());
    let overlap = assemble_closure(&task, "lean-v4", "manifest", "revision").unwrap();
    let overlap: serde_json::Value = serde_json::from_str(&overlap.source).unwrap();
    assert_eq!(overlap["modules"], doc["modules"]);
    task.nodes[0].deps.push("left".into());
    assert!(assemble_closure(&task, "lean-v4", "manifest", "revision").is_err());
    task.nodes[0].deps.clear();
    task.nodes[1].version += 1;
    let changed = assemble_closure(&task, "lean-v4", "manifest", "revision").unwrap();
    assert_ne!(changed.content_sha256, assembled.content_sha256);
    assert_eq!(doc["consumer"],"import PmClosureN4\ntheorem diamond : (∀ (n : Nat), (n = n)) := by\n  exact @PmClosureN4.closureResult\n");
}

#[test]
fn single_file_assembly_respects_explicit_narrow_node_imports_and_inherits_fallbacks() {
    let mut task = fixture();
    task.imports = vec!["Mathlib".into()];
    task.allowed_imports = vec!["Mathlib".into()];
    task.nodes[0].imports = vec![
        "Mathlib.Data.Nat.Sqrt".into(),
        "Mathlib.Tactic.Linarith".into(),
    ];

    let narrow = assemble_task(&task).unwrap();
    assert_eq!(
        narrow.effective_imports,
        BTreeSet::from([
            "Mathlib.Data.Nat.Sqrt".into(),
            "Mathlib.Tactic.Linarith".into(),
        ])
    );
    assert!(!narrow.source.starts_with("import Mathlib\n"));
    assert!(narrow.allowed_imports.contains("Mathlib"));

    // Non-empty shared_prelude still pulls in task.imports, matching Shared.lean in multi_file.
    task.shared_prelude = "def sharedConst : Nat := 1".into();
    let with_shared = assemble_task(&task).unwrap();
    assert!(with_shared.effective_imports.contains("Mathlib"));

    // Any node with empty node.imports also falls back to task.imports.
    task.shared_prelude.clear();
    let mut child = task.nodes[0].clone();
    child.id = "child".into();
    child.root = false;
    child.seq = 2;
    child.imports.clear();
    task.nodes[0].decomposed = true;
    task.nodes[0].children.push("child".into());
    task.nodes[0].body = Some("by exact @child".into());
    task.nodes.push(child);
    let inherited = assemble_task(&task).unwrap();
    assert!(inherited.effective_imports.contains("Mathlib"));
}

#[test]
fn can_promote_single_file_assembly_error_checks_full_multi_file_compatibility() {
    let mut task = fixture();
    task.nodes[0].helpers = "private theorem localFact : True := by trivial".into();
    let err = assemble_task(&task).unwrap_err();
    assert!(can_promote_single_file_assembly_error(&task, &err));

    // Unscoped `set_option` is accepted inside a single-file node section,
    // but rejected by `check_multi_file_fragment`; must not promote.
    let mut child = task.nodes[0].clone();
    child.id = "child".into();
    child.root = false;
    child.seq = 2;
    child.helpers = "set_option maxHeartbeats 400000".into();
    task.nodes[0].decomposed = true;
    task.nodes[0].children.push("child".into());
    task.nodes[0].body = Some("by exact @child".into());
    task.nodes.push(child);
    let err = assemble_task(&task).unwrap_err();
    assert!(!can_promote_single_file_assembly_error(&task, &err));
}
