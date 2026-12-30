//! Live contribution report derived from the current proof tree, historical proof
//! sessions and individual exploration events in the same read snapshot.

mod attribution;
#[path = "../contribution_impact.rs"]
mod impact;
#[cfg(test)]
mod tests;

use super::{decimal_round as round, tiers::classify_model};
use attribution::{
    known_names, public_attribution_key, MAX_PUBLIC_HARNESS_BYTES, MAX_PUBLIC_MODEL_BYTES,
};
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
        let impact = round(impact.get(name).copied().unwrap_or_default(), 2);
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
