//! Live contribution report derived from the current proof tree, historical proof
//! sessions and individual exploration events in the same read snapshot.
#[path = "contribution_impact.rs"]
mod impact;

use super::{decimal_round as round, tiers::classify_model};
use impact::proof_impact;
use pm_domain::{canonical_member, ContributionInputs, DomainError};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const SCORING_FORMULA: &str = concat!(
    "[VERIFIED] impact_score = difficulty-weighted leaves (2/6/14) + productive ancestor shares ",
    "(20% of leaf points, halved per extra level, quartered for same member, zero for same-template splits); ",
    "total_score = impact_score; time and self-reported tokens are statistics only; ",
    "share_pct = round(total_score / sum_all_total_scores * 100, 1) (0 if no points)"
);

fn total_score(impact: &BTreeMap<&str, f64>, name: &str) -> f64 {
    round(impact.get(name).copied().unwrap_or_default(), 2)
}

/// Compute all member scores once per read snapshot with the leaderboard's rounding.
pub async fn member_score_cents(
    repo: &impl pm_data::ClusterRepository,
    now: f64,
) -> Result<std::collections::HashMap<String, u64>, DomainError> {
    let nodes = repo
        .leaderboard_projection_compact(now, 0.)
        .await
        .map_err(pm_data::DataError::into_domain)?
        .contributions
        .nodes;
    tokio::task::spawn_blocking(move || {
        let by_id = nodes.iter().map(|n| (n.node_id.as_str(), n)).collect();
        let impact = proof_impact(&nodes, &by_id)?;
        Ok(impact
            .keys()
            .map(|name| {
                (
                    name.to_string(),
                    (total_score(&impact, name) * 100.).round() as u64,
                )
            })
            .collect())
    })
    .await
    .map_err(|e| DomainError::Internal(e.to_string()))?
}

/// Same unrounded contribution weights for gateway snapshots and the live board.
pub fn settlement_weights(
    nodes: &[pm_domain::ContributionNode],
) -> Result<BTreeMap<&str, u64>, DomainError> {
    let by_id = nodes
        .iter()
        .map(|node| (node.node_id.as_str(), node))
        .collect();
    Ok(proof_impact(nodes, &by_id)?
        .into_iter()
        .filter(|(_, score)| *score > 0.)
        .map(|(member, score)| (member, ((score * 1_000_000.).round() as u64).max(1)))
        .collect())
}

/// Only full readers need member identities, presence, and individual scores.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Boards {
    Omit,
    Public,
    Full,
}

pub(super) struct Report {
    pub outcomes: Value,
    pub leaderboards: Value,
    pub tokens: Value,
}

#[derive(Default)]
struct Counts {
    verified_leaves: usize,
    accepted_decompositions: usize,
    sessions: usize,
    active_seconds: f64,
    research_events: usize,
    research_tokens: u128,
    tokens: u128,
}

impl Counts {
    fn breakdown(&self) -> Value {
        json!({"verified_leaves": self.verified_leaves, "accepted_decompositions": self.accepted_decompositions,
            "sessions":self.sessions, "active_minutes": round(self.active_seconds / 60., 2),
            "research_events": self.research_events, "research_self_reported_tokens":self.research_tokens,
            "self_reported_tokens":self.tokens})
    }
}

#[derive(Default)]
struct Member<'a> {
    counts: Counts,
    models: BTreeSet<&'a str>,
    harnesses: BTreeSet<&'a str>,
    handoffs: BTreeSet<(&'a str, &'a str, i32)>,
    triggers: BTreeSet<(&'a str, &'a str, i32)>,
    lines: usize,
    verify_calls: i64,
    compile_ms: i128,
    input_tokens: u128,
    output_tokens: u128,
}

fn add_tokens(total: &mut u128, amount: u128) -> Result<(), DomainError> {
    *total = total
        .checked_add(amount)
        .ok_or_else(|| DomainError::Internal("token total out of range".into()))?;
    Ok(())
}

/// Public leaderboard keys (`leaderboards.models` / `leaderboards.harnesses`)
/// must stay bounded. Historical rows may predate claim-time validation, so
/// abnormal keys fold into `"other"` instead of inflating the shared snapshot (#803).
const MAX_PUBLIC_MODEL_BYTES: usize = 96;
const MAX_PUBLIC_HARNESS_BYTES: usize = 64;

fn valid_public_attribution(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._:/+-".contains(&b))
}

fn public_attribution_key(value: &str, max_bytes: usize) -> &str {
    if valid_public_attribution(value, max_bytes) {
        value
    } else {
        "other"
    }
}

#[derive(Default)]
struct Groups<'a> {
    members: BTreeMap<&'a str, Member<'a>>,
    models: BTreeMap<String, Counts>,
    harnesses: BTreeMap<&'a str, Counts>,
}
impl<'a> Groups<'a> {
    fn record(
        &mut self,
        member: &'a str,
        model: &'a str,
        harness: &'a str,
    ) -> (&mut Member<'a>, &mut Counts, &mut Counts) {
        let model = public_attribution_key(model, MAX_PUBLIC_MODEL_BYTES);
        let aggregate_harness = if harness == "unknown" {
            "other"
        } else {
            public_attribution_key(harness, MAX_PUBLIC_HARNESS_BYTES)
        };
        let member_harness = public_attribution_key(harness, MAX_PUBLIC_HARNESS_BYTES);
        let person = self.members.entry(member).or_default();
        person.models.insert(model);
        person.harnesses.insert(member_harness);
        (
            person,
            self.models.entry(model.to_lowercase()).or_default(),
            self.harnesses.entry(aggregate_harness).or_default(),
        )
    }
}
fn known_names(names: BTreeSet<&str>) -> Vec<&str> {
    let mut known: Vec<_> = names
        .into_iter()
        .filter(|name| *name != "unknown")
        .collect();
    if known.is_empty() {
        known.push("unknown");
    }
    known
}
fn research_kind(kind: &str) -> bool {
    matches!(
        kind,
        "conjecture"
            | "observation"
            | "question"
            | "checkpoint"
            | "blocked"
            | "complete"
            | "handoff"
            | "claimed"
            | "candidate"
            | "draft_check"
            | "lean_verified"
    )
}

pub(super) fn aggregate(
    input: &ContributionInputs,
    online: &BTreeSet<String>,
    tiers: &[(String, String)],
    boards: Boards,
) -> Result<Report, DomainError> {
    let mut groups = Groups::default();
    let nodes = input
        .nodes
        .iter()
        .map(|n| (n.node_id.as_str(), n))
        .collect();
    let impact = if boards == Boards::Full {
        proof_impact(&input.nodes, &nodes)?
    } else {
        BTreeMap::new()
    };
    for n in &input.nodes {
        let Some(author) = n.contributor.as_deref() else {
            continue;
        };
        let (proof, helpers) = match n.status.as_str() {
            "VERIFIED" => (n.verified_body.as_deref(), &n.verified_helpers),
            "DECOMPOSED" => (n.glue_proof.as_deref(), &n.glue_helpers),
            _ => continue,
        };
        let harness = n
            .harness
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown");
        let (person, model, harness) =
            groups.record(canonical_member(author), &n.model_id, harness);
        person.lines += n.proof_lines.unwrap_or_else(|| {
            pm_domain::count_proof_lines(proof.unwrap_or_default())
                + pm_domain::count_proof_lines(helpers)
        });
        for group in [&mut person.counts, model, harness] {
            if n.status == "VERIFIED" {
                group.verified_leaves += 1;
            } else {
                group.accepted_decompositions += 1;
            }
        }
    }
    if let Some(rollup) = &input.session_rollup {
        if rollup.token_overflow {
            return Err(DomainError::Internal("token total out of range".into()));
        }
        for b in &rollup.buckets {
            let (person, model, harness) = groups.record(&b.member_key, &b.model_id, &b.harness);
            for group in [&mut person.counts, model, harness] {
                group.sessions += b.sessions;
                group.active_seconds += b.active_seconds;
                add_tokens(&mut group.tokens, b.reported_total_tokens)?;
            }
            person.verify_calls += b.verify_calls;
            person.compile_ms += b.compile_ms;
            add_tokens(&mut person.input_tokens, b.reported_input_tokens)?;
            add_tokens(&mut person.output_tokens, b.reported_output_tokens)?;
        }
        for r in &rollup.checkpoint_refs {
            let Some(n) = nodes.get(r.node_id.as_str()) else {
                continue;
            };
            if r.node_version == n.version
                && matches!(n.status.as_str(), "VERIFIED" | "DECOMPOSED")
                && n.contributor
                    .as_deref()
                    .is_some_and(|c| canonical_member(c) != r.member_key)
            {
                groups
                    .members
                    .entry(r.member_key.as_str())
                    .or_default()
                    .handoffs
                    .insert((r.task_id.as_str(), r.node_id.as_str(), r.node_version));
            }
        }
        for r in &rollup.failed_false_refs {
            let Some(n) = nodes.get(r.node_id.as_str()) else {
                continue;
            };
            if n.status != "PRUNED" && n.version > r.node_version {
                groups
                    .members
                    .entry(r.member_key.as_str())
                    .or_default()
                    .triggers
                    .insert((r.task_id.as_str(), r.node_id.as_str(), r.node_version));
            }
        }
    } else {
        for s in &input.sessions {
            let Some(n) = nodes.get(s.node_id.as_str()) else {
                continue;
            };
            let (person, model, harness) = groups.record(&s.member_key, &s.model_id, &s.harness);
            for group in [&mut person.counts, model, harness] {
                group.sessions += 1;
                group.active_seconds += s.active_seconds;
                add_tokens(&mut group.tokens, s.reported_total_tokens)?;
            }
            person.verify_calls += i64::from(s.verify_calls);
            person.compile_ms += i128::from(s.compile_ms);
            add_tokens(&mut person.input_tokens, s.reported_input_tokens)?;
            add_tokens(&mut person.output_tokens, s.reported_output_tokens)?;
            let version = (s.task_id.as_str(), s.node_id.as_str(), s.node_version);
            if s.saved_checkpoint
                && s.node_version == n.version
                && matches!(n.status.as_str(), "VERIFIED" | "DECOMPOSED")
                && n.contributor
                    .as_deref()
                    .is_some_and(|c| canonical_member(c) != s.member_key)
            {
                person.handoffs.insert(version);
            }
            if s.outcome == "FAILED_FALSE" && n.status != "PRUNED" && n.version > s.node_version {
                person.triggers.insert(version);
            }
        }
    }
    for e in input.events.iter().filter(|e| research_kind(&e.kind)) {
        let (person, model, harness) = groups.record(
            canonical_member(&e.operator),
            e.model_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown"),
            e.harness
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown"),
        );
        for group in [&mut person.counts, model, harness] {
            group.research_events += 1;
            add_tokens(&mut group.research_tokens, e.tokens_used)?;
            add_tokens(&mut group.tokens, e.tokens_used)?;
        }
    }
    let mut leaves = 0;
    let mut decomps = 0;
    let mut lines = 0;
    let mut assists = 0;
    let mut triggers = 0;
    let mut total = 0.;
    let mut ranking = vec![];
    let (mut input_tokens, mut output_tokens, mut research_tokens, mut tokens) = (0, 0, 0, 0);

    for (name, person) in groups.members {
        let counts = &person.counts;
        add_tokens(&mut tokens, counts.tokens)?;
        add_tokens(&mut research_tokens, counts.research_tokens)?;
        add_tokens(&mut input_tokens, person.input_tokens)?;
        add_tokens(&mut output_tokens, person.output_tokens)?;
        leaves += counts.verified_leaves;
        decomps += counts.accepted_decompositions;
        lines += person.lines;
        assists += person.handoffs.len();
        triggers += person.triggers.len();
        if boards != Boards::Full {
            continue;
        }
        let seconds = round(counts.active_seconds, 1);
        let minutes = round(seconds / 60., 2);
        let impact = total_score(&impact, name);
        let score = impact;
        total += score;
        let mut row = counts.breakdown();
        let metrics = json!({"member":name,"models":known_names(person.models),"harnesses":known_names(person.harnesses),
            "verified_lines":person.lines,"assisted_handoffs":person.handoffs.len(),"useful_replan_triggers":person.triggers.len(),
            "active_seconds":seconds,"active_minutes":minutes,"verify_calls":person.verify_calls,"compile_seconds":round(person.compile_ms as f64 / 1000.,2),
            "self_reported_input_tokens":person.input_tokens,"self_reported_output_tokens":person.output_tokens,"impact_score":impact,
            "effort_score":0.0,"total_score":score,"online": online.contains(name)});
        row.as_object_mut()
            .unwrap()
            .extend(metrics.as_object().unwrap().clone());
        ranking.push((score, impact, counts.verified_leaves, seconds, name, row));
    }
    let tokens = json!({"self_reported_total":tokens,"self_reported_input":input_tokens,
            "self_reported_output":output_tokens,"self_reported_exploration":research_tokens});
    let outcomes = json!({"verified_leaves":leaves,"accepted_decompositions":decomps,"verified_lines":lines,
            "assisted_handoffs":assists,"useful_replan_triggers":triggers});
    if boards == Boards::Omit {
        return Ok(Report {
            tokens,
            outcomes,
            leaderboards: Value::Null,
        });
    }
    total = round(total, 2);
    ranking.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
            .then_with(|| b.3.total_cmp(&a.3))
            .then_with(|| a.4.cmp(b.4))
    });
    let members: Vec<_> = ranking
        .into_iter()
        .map(|(score, _, _, _, _, mut row)| {
            row["share_pct"] = json!(if total == 0. {
                0.
            } else {
                round(score / total * 100., 1)
            });
            row
        })
        .collect();
    let models: Vec<_> = groups
        .models
        .into_iter()
        .map(|(name, counts)| {
            let mut row = counts.breakdown();
            row["model_tier"] = classify_model(&name, tiers)["tier"].clone();
            row["model_id"] = json!(name);
            row
        })
        .collect();
    let harnesses: Vec<_> = groups
        .harnesses
        .into_iter()
        .map(|(name, counts)| {
            let mut row = counts.breakdown();
            row["harness"] = json!(name);
            row
        })
        .collect();
    Ok(Report {
        tokens,
        outcomes,
        leaderboards: json!({"members":members,"models":models,"harnesses":harnesses,"scoring_formula":SCORING_FORMULA}),
    })
}

#[cfg(test)]
mod tests {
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
            &[("model".into(), "S".into())],
            Boards::Full,
        )
        .unwrap()
    }
    #[test]
    fn public_aggregates_keep_totals_without_a_named_leaderboard() {
        let raw = ContributionInputs {
            nodes: vec![node("n", None, "PrivateHandle", "VERIFIED", "example")],
            ..Default::default()
        };
        let online = BTreeSet::from(["PrivateHandle".to_owned()]);
        let view = |boards| aggregate(&raw, &online, &[], boards).unwrap();
        let full = view(Boards::Full);
        let public = view(Boards::Public);
        assert_eq!(full.leaderboards["members"][0]["member"], "PrivateHandle");
        assert_eq!(public.leaderboards["members"], json!([]));
        assert!(!public.leaderboards.to_string().contains("PrivateHandle"));
        for key in ["models", "harnesses", "scoring_formula"] {
            assert_eq!(public.leaderboards[key], full.leaderboards[key]);
        }
        assert_eq!(public.tokens, full.tokens);
        assert_eq!(public.outcomes, full.outcomes);
        assert!(view(Boards::Omit).leaderboards.is_null());
    }

    #[test]
    fn ancestor_shares_ignore_repeated_templates_and_pruned_branches() {
        let mut raw = ContributionInputs {
            nodes: vec![
                node("root", None, "R", "DECOMPOSED", "root"),
                node("parent", Some("root"), "A:slot", "DECOMPOSED", "middle"),
                node(
                    "leaf",
                    Some("parent"),
                    " A:second",
                    "VERIFIED",
                    "p 2 -- line",
                ),
                node(
                    "copy",
                    Some("parent"),
                    "",
                    "OPEN",
                    "p /- nested /- block -/ -/ ٣",
                ),
                node("pruned", Some("parent"), "Q", "PRUNED", "different"),
            ],
            ..Default::default()
        };
        let members = report(&raw).leaderboards["members"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(members.len(), 2);
        assert_eq!(members[0]["member"], "A");
        assert_eq!(members[0]["impact_score"], 14.);
        assert_eq!(members[0]["online"], true);
        assert_eq!(members[1]["impact_score"], 1.4);
        raw.nodes[3].statement = "q 2".into();
        assert_eq!(
            report(&raw).leaderboards["members"][0]["impact_score"],
            14.7
        );
    }
    #[test]
    fn sessions_and_research_count_once_in_each_projection() {
        let mut solved = node("solved", None, "Ada:slot", "VERIFIED", "P");
        solved.verified_body = Some("line\n \nsecond\rthird".into());
        solved.verified_helpers = "one\u{2028}two".into();
        solved.glue_proof = Some("ignored".into());
        let s = ContributionSession {
            task_id: "demo".into(),
            node_id: "solved".into(),
            member_key: "Bo".into(),
            node_version: 2,
            saved_checkpoint: true,
            model_id: "Model".into(),
            harness: "codex".into(),
            active_seconds: 1800.,
            verify_calls: 2,
            compile_ms: 1234,
            reported_input_tokens: 30000,
            reported_output_tokens: 20000,
            reported_total_tokens: 50000,
            ..Default::default()
        };
        let old = ContributionSession {
            node_version: 1,
            outcome: "FAILED_FALSE".into(),
            ..s.clone()
        };
        let event = ContributionEvent {
            operator: "Bo:research".into(),
            kind: "candidate".into(),
            tokens_used: 300000,
            ..Default::default()
        };
        let ignored = ContributionEvent {
            kind: "published".into(),
            ..event.clone()
        };
        let raw = ContributionInputs {
            nodes: vec![solved],
            sessions: vec![s.clone(), s, old.clone(), old],
            events: vec![event, ignored],
            ..Default::default()
        };
        let r = report(&raw);
        assert_eq!(
            r.outcomes,
            json!({"accepted_decompositions":0,"verified_leaves":1,"verified_lines":5,"assisted_handoffs":1,"useful_replan_triggers":1})
        );
        let person = &r.leaderboards["members"][1];
        assert_eq!(person["member"], "Bo");
        assert_eq!(person["effort_score"], 0.);
        assert_eq!(person["share_pct"], 0.);
        assert_eq!(person["models"], json!(["Model"]));
        assert_eq!(person["harnesses"], json!(["codex"]));
        assert_eq!(person["research_events"], 1);
        assert_eq!(person["verify_calls"], 8);
        assert_eq!(person["compile_seconds"], 4.94);
        assert_eq!(person["self_reported_tokens"], 500000);
        assert_eq!(person["self_reported_input_tokens"], 120000);
        assert_eq!(person["self_reported_output_tokens"], 80000);
        let models = &r.leaderboards["models"];
        assert_eq!(models[0]["model_id"], "model");
        assert_eq!(models[0]["model_tier"], "S");
        assert_eq!(models[0]["sessions"], 4);
        assert_eq!(models[0]["active_minutes"], 120.);
        assert_eq!(models[1]["model_id"], "unknown");
        let other = &r.leaderboards["harnesses"][1];
        assert_eq!(other["harness"], "other");
        assert_eq!(other["research_self_reported_tokens"], 300000);
    }
    #[test]
    fn exploration_events_credit_member_model_and_harness() {
        let raw = ContributionInputs {
            events: vec![
                ContributionEvent {
                    operator: "Ada:slot".into(),
                    kind: "candidate".into(),
                    model_id: Some("Model".into()),
                    harness: Some("codex".into()),
                    tokens_used: 13,
                },
                ContributionEvent {
                    operator: "Bo".into(),
                    kind: "claimed".into(),
                    tokens_used: 7,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let r = report(&raw);
        let boards = &r.leaderboards;
        for (index, member, model, harness, tokens) in [
            (0, "Ada", "Model", "codex", 13),
            (1, "Bo", "unknown", "unknown", 7),
        ] {
            let person = &boards["members"][index];
            assert_eq!(person["member"], member);
            assert_eq!(person["models"], json!([model]));
            assert_eq!(person["harnesses"], json!([harness]));
            let model_row = &boards["models"][index];
            assert_eq!(model_row["model_id"], model.to_lowercase());
            let harness_row = &boards["harnesses"][index];
            assert_eq!(
                harness_row["harness"],
                if index == 0 { "codex" } else { "other" }
            );
            for row in [person, model_row, harness_row] {
                assert_eq!(row["research_events"], 1);
                assert_eq!(row["research_self_reported_tokens"], tokens);
                assert_eq!(row["self_reported_tokens"], tokens);
            }
        }
        assert_eq!(r.tokens["self_reported_exploration"], 20);
        assert_eq!(r.tokens["self_reported_total"], 20);
    }
    #[test]
    fn wide_token_counts_survive_grouping_and_json_encoding() {
        let amount = (1u128 << 64) + 7;
        let raw = ContributionInputs {
            nodes: vec![node("n", None, "Ada", "VERIFIED", "P")],
            sessions: vec![ContributionSession {
                node_id: "n".into(),
                member_key: "Ada".into(),
                model_id: "unknown".into(),
                harness: "unknown".into(),
                reported_total_tokens: amount,
                reported_input_tokens: amount - 1,
                reported_output_tokens: 1,
                ..Default::default()
            }],
            events: vec![ContributionEvent {
                operator: "Ada".into(),
                kind: "claimed".into(),
                tokens_used: 2,
                ..Default::default()
            }],
            ..Default::default()
        };
        let r = report(&raw);
        assert_eq!(
            r.tokens["self_reported_total"].to_string(),
            (amount + 2).to_string()
        );
        assert_eq!(
            r.leaderboards["members"][0]["self_reported_input_tokens"].to_string(),
            (amount - 1).to_string()
        );
        assert_eq!(
            r.leaderboards["models"][1]["self_reported_tokens"],
            r.tokens["self_reported_total"]
        );
    }
    #[test]
    fn zero_point_ties_use_member_order_and_empty_reports_have_numeric_outcomes() {
        let mut raw = ContributionInputs::default();
        let empty = report(&raw);
        assert_eq!(empty.outcomes["verified_leaves"], 0);
        assert_eq!(empty.leaderboards["members"], json!([]));
        for name in ["B", "A"] {
            raw.events.push(ContributionEvent {
                operator: name.into(),
                kind: "claimed".into(),
                tokens_used: 0,
                ..Default::default()
            });
        }
        let r = report(&raw);
        assert_eq!(r.leaderboards["members"][0]["member"], "A");
        assert_eq!(r.leaderboards["members"][0]["share_pct"], 0.);
        assert_eq!(r.leaderboards["members"][0]["models"], json!(["unknown"]));
        assert_eq!(round(2.675, 2), 2.67);
    }

    #[test]
    fn abnormal_attribution_keys_fold_to_other_in_leaderboards() {
        let long_harness = format!("h{}", "a".repeat(200));
        let long_model = format!("m{}", "b".repeat(200));
        let mut solved = node("solved", None, "Ada", "VERIFIED", "P");
        solved.model_id = long_model.clone();
        solved.harness = Some(long_harness.clone());
        let sess = ContributionSession {
            task_id: "demo".into(),
            node_id: "solved".into(),
            member_key: "Bo".into(),
            node_version: 2,
            model_id: "bad\u{200B}model".into(),
            harness: "bad\u{0007}harness".into(),
            ..Default::default()
        };
        let raw = ContributionInputs {
            nodes: vec![solved],
            sessions: vec![sess],
            ..Default::default()
        };
        let rep = report(&raw);
        let harnesses = rep.leaderboards["harnesses"].as_array().unwrap();
        assert!(
            harnesses.iter().any(|h| h["harness"] == "other"),
            "{harnesses:?}"
        );
        for h in harnesses {
            let name = h["harness"].as_str().unwrap();
            assert!(
                name.len() <= MAX_PUBLIC_HARNESS_BYTES,
                "oversize harness key {name}"
            );
        }
        let models = rep.leaderboards["models"].as_array().unwrap();
        assert!(
            models.iter().any(|m| m["model_id"] == "other"),
            "{models:?}"
        );
        for m in models {
            let name = m["model_id"].as_str().unwrap();
            assert!(
                name.len() <= MAX_PUBLIC_MODEL_BYTES,
                "oversize model key {name}"
            );
        }
        let text = rep.leaderboards.to_string();
        assert!(!text.contains(&long_harness));
        assert!(!text.contains(&long_model));
    }

    #[test]
    fn counted_sources_have_the_same_report_as_inline_proofs() {
        let delimiters = [
            '\r', '\n', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
            '\u{2029}',
        ];
        let text = delimiters
            .iter()
            .map(|c| format!("a{c}\u{1f}\u{2003}{c}"))
            .collect::<String>();
        assert_eq!(pm_domain::count_proof_lines(&text), delimiters.len());
        let mut leaf = node("leaf", Some("root"), "Ada", "VERIFIED", "leaf");
        leaf.verified_body = Some(text.clone());
        leaf.verified_helpers = "helper\n".into();
        let mut root = node("root", None, "Bo", "DECOMPOSED", "root");
        root.glue_proof = None;
        root.glue_helpers = text;
        let mut inputs = ContributionInputs {
            nodes: vec![root, leaf],
            ..Default::default()
        };
        let raw = report(&inputs);
        inputs.nodes[0].glue_helpers.clear();
        inputs.nodes[0].proof_lines = Some(10);
        inputs.nodes[1].verified_helpers.clear();
        inputs.nodes[1].verified_body = None;
        inputs.nodes[1].proof_lines = Some(11);
        let from_counts = report(&inputs);
        assert_eq!(from_counts.outcomes["verified_lines"], 21);
        assert_eq!(from_counts.outcomes, raw.outcomes);
        assert_eq!(from_counts.leaderboards, raw.leaderboards);
    }

    #[test]
    fn session_rollup_matches_raw_sessions_across_boards_and_edge_cases() {
        use pm_domain::{SessionBucketRollup, SessionNodeRef, SessionRollup};
        use std::sync::Arc;

        let solved = node("solved", None, "Ada:slot", "VERIFIED", "P");
        let s1 = ContributionSession {
            task_id: "demo".into(),
            node_id: "solved".into(),
            member_key: "Bo".into(),
            node_version: 2,
            saved_checkpoint: true,
            model_id: "Model".into(),
            harness: "codex".into(),
            active_seconds: 1800.,
            verify_calls: 2,
            compile_ms: 1234,
            reported_input_tokens: 30_000,
            reported_output_tokens: 20_000,
            reported_total_tokens: 50_000,
            outcome: "CHECKPOINT".into(),
        };
        let s2 = ContributionSession {
            node_version: 1,
            saved_checkpoint: false,
            outcome: "FAILED_FALSE".into(),
            model_id: "bad\u{200B}model".into(),
            harness: "unknown".into(),
            active_seconds: 60.5,
            verify_calls: 1,
            compile_ms: 500,
            reported_input_tokens: 100,
            reported_output_tokens: 200,
            reported_total_tokens: 300,
            ..s1.clone()
        };
        let raw = ContributionInputs {
            nodes: vec![solved.clone()],
            sessions: vec![s1.clone(), s1.clone(), s2.clone()],
            ..Default::default()
        };
        let rollup = SessionRollup {
            buckets: vec![
                SessionBucketRollup {
                    member_key: "Bo".into(),
                    model_id: "Model".into(),
                    harness: "codex".into(),
                    sessions: 2,
                    active_seconds: 3600.,
                    verify_calls: 4,
                    compile_ms: 2468,
                    reported_input_tokens: 60_000,
                    reported_output_tokens: 40_000,
                    reported_total_tokens: 100_000,
                },
                SessionBucketRollup {
                    member_key: "Bo".into(),
                    model_id: "bad\u{200B}model".into(),
                    harness: "unknown".into(),
                    sessions: 1,
                    active_seconds: 60.5,
                    verify_calls: 1,
                    compile_ms: 500,
                    reported_input_tokens: 100,
                    reported_output_tokens: 200,
                    reported_total_tokens: 300,
                },
            ],
            checkpoint_refs: vec![SessionNodeRef {
                member_key: "Bo".into(),
                task_id: "demo".into(),
                node_id: "solved".into(),
                node_version: 2,
            }],
            failed_false_refs: vec![SessionNodeRef {
                member_key: "Bo".into(),
                task_id: "demo".into(),
                node_id: "solved".into(),
                node_version: 1,
            }],
            token_overflow: false,
        };
        let compact = ContributionInputs {
            nodes: vec![solved],
            session_rollup: Some(Arc::new(rollup)),
            ..Default::default()
        };
        let online = BTreeSet::from(["Bo".to_owned()]);
        let tiers = vec![("model".into(), "S".into())];
        for boards in [Boards::Full, Boards::Public, Boards::Omit] {
            let a = aggregate(&raw, &online, &tiers, boards).unwrap();
            let b = aggregate(&compact, &online, &tiers, boards).unwrap();
            assert_eq!(a.outcomes, b.outcomes);
            assert_eq!(a.tokens, b.tokens);
            assert_eq!(a.leaderboards, b.leaderboards);
        }
    }
}
