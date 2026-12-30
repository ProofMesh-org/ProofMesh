use super::*;
use pm_domain::{ContributionEvent, ContributionNode, ContributionSession};

fn node(
    id: &str,
    parent: Option<&str>,
    author: &str,
    status: &str,
    statement: &str,
) -> ContributionNode {
    ContributionNode {
        node_id: id.into(),
        parent_node_id: parent.map(str::to_owned),
        contributor: Some(author.into()),
        status: status.into(),
        difficulty: "hard".into(),
        statement: statement.into(),
        version: 2,
        model_id: "MODEL".into(),
        harness: Some("codex".into()),
        ..Default::default()
    }
}
fn report(inputs: &ContributionInputs) -> Report {
    aggregate(
        inputs,
        &BTreeSet::from(["A".to_owned()]),
        &TierConfig {
            tier_overrides: vec![("model".into(), "S".into())],
            ..Default::default()
        },
        Boards::Full,
    )
    .unwrap()
}

// Keep the original libtest names by including the cases in this module.
include!("attribution.rs");
include!("leaderboards.rs");
include!("rollups.rs");
