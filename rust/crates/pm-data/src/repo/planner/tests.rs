use super::helpers::canonical_node_lock_order;

#[test]
fn canonical_node_lock_order_sorts_ascending_and_deduplicates() {
    let input = vec![
        "node-c".to_string(),
        "node-a".to_string(),
        "node-b".to_string(),
        "node-a".to_string(),
        "node-c".to_string(),
    ];
    assert_eq!(
        canonical_node_lock_order(input),
        vec![
            "node-a".to_string(),
            "node-b".to_string(),
            "node-c".to_string(),
        ]
    );
    assert!(canonical_node_lock_order(Vec::new()).is_empty());
    assert_eq!(
        canonical_node_lock_order(vec!["only".to_string()]),
        vec!["only".to_string()]
    );
}
