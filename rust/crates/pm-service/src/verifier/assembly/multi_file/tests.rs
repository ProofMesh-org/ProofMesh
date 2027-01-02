use super::*;
use pm_domain::MultiMergeExportNode;

fn sample_header() -> MultiMergeExportHeader {
    MultiMergeExportHeader {
        format_version: MULTI_FILE_FORMAT_VERSION,
        task_id: "L-demo-mf".into(),
        merge_version: 3,
        module_name: "Conjectures.Demo.Multi".into(),
        frozen_statement: "theorem demo_root (n : Nat) : n = n".into(),
        imports: vec!["Init".into()],
        allowed_imports: vec!["Init".into(), "Mathlib".into()],
        shared_prelude: "def sharedId (x : Nat) : Nat := x".into(),
    }
}

#[test]
fn multi_file_renders_isolated_modules_and_deterministic_manifest() {
    let header = sample_header();
    let plan = MultiFileTaskPlan::from_header(&header).unwrap();
    let topo = vec![
        MultiMergeTopologyNode {
            id: "root".into(),
            seq: 1,
            root: true,
            statement: header.frozen_statement.clone(),
            imports: vec![],
            deps: vec![],
            children: vec!["leaf_a".into()],
            decomposed: true,
            has_body: true,
        },
        MultiMergeTopologyNode {
            id: "leaf_a".into(),
            seq: 2,
            root: false,
            statement: "∀ n : Nat, n = n".into(),
            imports: vec!["Init".into()],
            deps: vec![],
            children: vec![],
            decomposed: false,
            has_body: true,
        },
    ];
    let validated = validate_and_order_topology(&topo, &header.frozen_statement).unwrap();
    assert_eq!(validated.order, vec![1, 0]);
    assert_eq!(validated.root_seq, 1);

    let shared = render_shared_module(&plan).unwrap().unwrap();
    assert_eq!(shared.rel_path, "ProofMeshTask/Shared.lean");
    assert!(shared.content.contains("namespace ProofMesh.Shared"));

    let leaf_node = MultiMergeExportNode {
        id: "leaf_a".into(),
        seq: 2,
        root: false,
        statement: "∀ n : Nat, n = n".into(),
        imports: vec!["Init".into()],
        deps: vec![],
        children: vec![],
        body: Some("by intro n; rfl".into()),
        helpers: "@[simp] lemma aux_rfl (k : Nat) : k = k := rfl".into(),
        decomposed: false,
    };
    let root_node = MultiMergeExportNode {
        id: "root".into(),
        seq: 1,
        root: true,
        statement: header.frozen_statement.clone(),
        imports: vec![],
        deps: vec![],
        children: vec!["leaf_a".into()],
        body: Some("by intro n; exact leaf_a n".into()),
        helpers: String::new(),
        decomposed: true,
    };

    let leaf_file = render_node_module(&plan, &leaf_node, &validated.seq_by_id).unwrap();
    assert_eq!(leaf_file.rel_path, "ProofMeshTask/Node_n2.lean");
    assert!(leaf_file.content.contains("@[local simp]"));
    assert!(leaf_file.content.contains("import ProofMeshTask.Shared"));

    let root_node_file = render_node_module(&plan, &root_node, &validated.seq_by_id).unwrap();
    assert!(root_node_file
        .content
        .contains("import ProofMeshTask.Node_n2"));
    assert!(root_node_file
        .content
        .contains("let leaf_a := @ProofMesh.Node_n2.goal"));

    let contract_file = render_contract_module(&plan).unwrap();
    assert_eq!(contract_file.rel_path, "ProofMeshTask/Contract.lean");
    assert!(contract_file
        .content
        .contains("import ProofMeshTask.Shared"));
    assert!(!contract_file.content.contains("Node_n"));
    assert!(!contract_file.content.contains("ProofMeshTask.Root"));
    assert!(contract_file
        .content
        .contains("namespace ProofMesh.Contract\nabbrev proofMeshFrozenContract : Prop :="));

    let root_file =
        render_root_module(&plan, validated.root_seq, &validated.root_statement).unwrap();
    assert!(root_file
        .content
        .contains("import ProofMeshTask.Contract\n"));
    assert!(root_file
        .content
        .contains("theorem demo_root : (∀ (n : Nat), (n = n)) :="));
    assert!(root_file.content.contains(
        "example : _root_.ProofMesh.Contract.proofMeshFrozenContract := @_root_.demo_root"
    ));
    assert!(!root_file
        .content
        .contains("private abbrev proofMeshRootFrozenContract"));

    let audit_file = render_audit_module(&plan).unwrap();
    assert!(audit_file
        .content
        .contains("import ProofMeshTask.Contract\nimport ProofMeshTask.Root\n"));
    assert!(audit_file
        .content
        .contains("theorem proofMeshAuditCheckedTarget :"));
    assert!(audit_file
        .content
        .contains("_root_.ProofMesh.Contract.proofMeshFrozenContract :=\n  @_root_.demo_root"));
    assert!(audit_file.content.contains("collectAxioms target"));
    assert!(audit_file.content.contains("collectAxioms checked"));
    assert!(audit_file.content.contains("PM_MULTI_MERGE_AUDIT_OK"));

    // Order-independent manifest digest.
    let mut b1 = MultiFileManifestBuilder::new(plan.clone());
    b1.push_auxiliary(&shared);
    b1.push_auxiliary(&contract_file);
    b1.push_node("leaf_a", 2, &leaf_file);
    b1.push_node("root", 1, &root_node_file);
    b1.push_auxiliary(&root_file);
    b1.push_auxiliary(&audit_file);
    let m1 = b1.finish();

    let mut b2 = MultiFileManifestBuilder::new(plan);
    b2.push_auxiliary(&audit_file);
    b2.push_node("root", 1, &root_node_file);
    b2.push_auxiliary(&root_file);
    b2.push_node("leaf_a", 2, &leaf_file);
    b2.push_auxiliary(&contract_file);
    b2.push_auxiliary(&shared);
    let m2 = b2.finish();

    assert_eq!(m1.manifest_sha256, m2.manifest_sha256);
    assert_eq!(m1.node_count, 2);
    assert_eq!(m1.files.len(), 6);
}

#[test]
fn multi_file_node_limit_includes_generated_source() {
    let header = sample_header();
    let plan = MultiFileTaskPlan::from_header(&header).unwrap();
    let render = |padding: usize| {
        let node = MultiMergeExportNode {
            id: "root".into(),
            seq: 1,
            root: true,
            statement: header.frozen_statement.clone(),
            imports: vec![],
            deps: vec![],
            children: vec![],
            body: Some(format!("by exact {}rfl", " ".repeat(padding))),
            helpers: String::new(),
            decomposed: false,
        };
        render_node_module(&plan, &node, &BTreeMap::new())
    };

    // Measure the wrapper so the boundary stays exact when the template changes.
    let limit = MAX_MULTI_FILE_MODULE_BYTES;
    let padding = limit - render(0).unwrap().content.len();
    assert_eq!(render(padding).unwrap().content.len(), limit);
    let error = render(padding + 1).unwrap_err();
    assert!(error.to_string().contains(&format!(
        "({} bytes) exceeds {limit} byte per-module limit",
        limit + 1
    )));
}

#[test]
fn topology_rejects_cycles_unreachable_and_reserved_package_import() {
    let mut bad_header = sample_header();
    bad_header.imports.push("ProofMeshTask.Evil".into());
    assert!(MultiFileTaskPlan::from_header(&bad_header).is_err());

    let cyc = vec![MultiMergeTopologyNode {
        id: "root".into(),
        seq: 1,
        root: true,
        statement: "True".into(),
        imports: vec![],
        deps: vec!["root".into()],
        children: vec![],
        decomposed: false,
        has_body: true,
    }];
    assert!(validate_and_order_topology(&cyc, "True").is_err());
}

#[test]
fn multi_file_guard_allows_legacy_private_helpers_and_blocks_meta_exec() {
    let header = sample_header();
    let plan = MultiFileTaskPlan::from_header(&header).unwrap();
    let mut seq_by_id = BTreeMap::new();
    seq_by_id.insert("leaf".into(), 2);

    let private_ok = MultiMergeExportNode {
        id: "leaf".into(),
        seq: 2,
        root: false,
        statement: "True".into(),
        imports: vec!["Init".into()],
        deps: vec![],
        children: vec![],
        body: Some("by exact helper".into()),
        helpers: "private lemma helper : True := trivial".into(),
        decomposed: false,
    };
    let rendered = render_node_module(&plan, &private_ok, &seq_by_id).unwrap();
    assert!(rendered.content.contains("private lemma helper"));

    for forbidden in [
        "run_cmd pure ()",
        "run_tac pure ()",
        "run_elab pure ()",
        "def x := by_elab pure ()",
        "builtin_initialize pure ()",
        "initialize pure ()",
        "elab \"foo\" : term => pure ()",
        "macro \"foo\" : term => `(0)",
        "macro_rules | `(0) => `(0)",
        "syntax \"foo\" : term",
        "notation \"foo\" => 0",
        "infix:65 \" +++ \" => Nat.add",
        "attribute [instance] helper",
        "set_option debug.skipKernelTC true",
        "instance : Inhabited Unit := ⟨()⟩",
        "@[init helper] def x : Nat := 0",
        "@[csimp] lemma c : True := trivial",
        "axiom bad : False",
        "def x := `(1 + 1)",
        "def x := IO.FS.readFile \"/etc/passwd\"",
        "def x := System.FilePath.mk \"/tmp\"",
        "def x := Lean.Meta.whnf",
        "def x := BaseIO.toIO",
        "def x := include_str \"/etc/hosts\"",
        "#eval 1 + 1",
        "#print axioms True",
        "def x := `(term| 1)",
        "def x := $(foo)",
        "import Evil",
        "unsafe def bad : Nat := 0",
        "export Nat (succ)",
        "end",
        "def proofMeshAuditFrozenContract := True",
        "def proofMeshFrozenContract := True",
        "def proofMeshAuditCheckedTarget := True",
        "def x := ProofMesh.«Node_n1».goal",
        "lemma nul : True := trivial\0",
        "lemma bidi\u{202e} : True := trivial",
    ] {
        let mut bad = private_ok.clone();
        bad.helpers = forbidden.into();
        assert!(
            render_node_module(&plan, &bad, &seq_by_id).is_err(),
            "expected multi-file guard to reject {forbidden:?}"
        );
    }

    // Wildcard sort statements render a public Contract.lean abbrev without
    // importing any Node_n* module.
    let mut wildcard_header = sample_header();
    wildcard_header.frozen_statement = "theorem wildcard_root {α : Type _} (x : α) : x = x".into();
    let wildcard_plan = MultiFileTaskPlan::from_header(&wildcard_header).unwrap();
    let wildcard_contract = render_contract_module(&wildcard_plan).unwrap();
    assert!(wildcard_contract
        .content
        .contains("abbrev proofMeshFrozenContract (witness :"));
    assert!(!wildcard_contract.content.contains("private abbrev"));
    assert!(!wildcard_contract.content.contains("Node_n"));
}
