use super::*;

#[test]
fn rejects_copies_but_preserves_tokens() {
    let parent = "theorem Demo.parent : f x = 3";
    for child in [
        "f x=3",
        "lemma other : ((f x = 3))",
        "f /- a /- b -/ -/ x = 3 -- note",
    ] {
        assert!(check_child(parent, child)
            .unwrap_err()
            .contains("PARENT_COPY"));
    }
    for child in ["fx = 3", "f x = 4", "f X = 3", "True → f x = 3"] {
        check_child(parent, child).unwrap();
    }
    check_child("s = \"a b\"", "s = \"ab\"").unwrap();
    assert_eq!(tokens("((x)+(y))"), tokens("(x)+(y)"));
}

#[test]
fn rejects_only_bare_constants() {
    for child in [
        "True",
        "((False))",
        "⊤",
        "⊥",
        "theorem stub : _root_.True",
        "/- note -/",
        "/-/- -/\nTrue\n-- -/",
    ] {
        assert!(check_child("G", child).unwrap_err().contains("EMPTY_GOAL"));
    }
    check_child("G", "P → False").unwrap();
    check_child("G", "True ∧ P").unwrap();
}

#[test]
fn type_ascriptions_do_not_rename_numbers_or_constants() {
    assert_ne!(shape("(0 : ℕ) < n"), shape("(1 : ℕ) < n"));
    assert_ne!(shape("(2 : ℤ) = 2"), shape("(3 : ℤ) = 3"));
    assert_ne!(shape("(pi : ℝ) < n"), shape("(tau : ℝ) < n"));
    assert_ne!(shape("(⊤ : Prop)"), shape("(⊥ : Prop)"));
    assert_eq!(
        shape("∀ (num : Nat), P num"),
        shape("∀ (next : Nat), P next")
    );
}

#[test]
fn counts_consecutive_nodes_through_shared_edges() {
    let mut statements = HashMap::from([
        ("a", "P x"),
        ("b", "P y"),
        ("c", "P z"),
        ("d", "P w"),
        ("e", "Q x"),
    ]);
    let edges = [("a", "b"), ("b", "c"), ("c", "d"), ("e", "b")];
    check_split("b", &["c"], &statements, edges[..2].iter().copied()).unwrap();
    for (parent, child) in [("a", "b"), ("b", "c"), ("c", "d")] {
        assert!(
            check_split(parent, &[child], &statements, edges.into_iter())
                .unwrap_err()
                .contains("SHAPE_LIMIT")
        );
    }
    statements.insert("b", "Different y");
    check_split("c", &["d"], &statements, edges.into_iter()).unwrap();
    assert_eq!(shape("∀ num : Nat, P num"), shape("∀ next : Nat, P next"));
    assert_ne!(shape("P x x"), shape("P x y"));
    assert_ne!(shape("P 2"), shape("P 3"));
}

#[test]
fn rejects_residual_parent_after_supplied_lemma() {
    let p = "∀ n : ℕ, ∃ m : ℕ, n < m";
    let q = "∀ n : ℕ, n = n";
    let qp = "(∀ n : ℕ, n = n) → (∀ n : ℕ, ∃ m : ℕ, n < m)";
    let statements = HashMap::from([("parent", p), ("lemma", q), ("residual", qp)]);
    let error = check_split(
        "parent",
        &["lemma", "residual"],
        &statements,
        [("parent", "lemma"), ("parent", "residual")].into_iter(),
    )
    .unwrap_err();
    assert!(error.contains("REFLECTOR_RESIDUAL_GOAL"));
    assert!(error.contains("residual"));
    assert!(error.contains("lemma"));
    assert!(error.contains("submit the independent lemma separately"));
}

#[test]
fn rejects_multiple_supplied_premises_and_shared_references() {
    let statements = HashMap::from([
        ("parent", "P"),
        ("shared_q", "Q"),
        ("new_r", "R"),
        ("residual", "R → (Q → P)"),
    ]);
    let error = check_split(
        "parent",
        &["shared_q", "new_r", "residual"],
        &statements,
        [
            ("parent", "shared_q"),
            ("parent", "new_r"),
            ("parent", "residual"),
        ]
        .into_iter(),
    )
    .unwrap_err();
    assert!(error.contains("REFLECTOR_RESIDUAL_GOAL"));
    assert!(error.contains("shared_q"));
    assert!(error.contains("new_r"));
}

#[test]
fn allows_conditional_implications_and_unsupplied_premises() {
    let statements = HashMap::from([
        ("parent", "P"),
        ("positive", "Q → P"),
        ("negative", "¬ Q → P"),
    ]);
    check_split(
        "parent",
        &["positive", "negative"],
        &statements,
        [("parent", "positive"), ("parent", "negative")].into_iter(),
    )
    .unwrap();

    let statements = HashMap::from([("parent", "P"), ("residual", "Q → P")]);
    check_split(
        "parent",
        &["residual"],
        &statements,
        [("parent", "residual")].into_iter(),
    )
    .unwrap();
}
