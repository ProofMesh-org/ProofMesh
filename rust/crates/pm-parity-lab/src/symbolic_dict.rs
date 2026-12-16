//! Rust port of the #725 pilot `lab.py`: 3×3 convolution dictionary,
//! meet-in-the-middle signed rectangle covers, canonical `family_id`
//! de-duplication, an exact integer separator certificate, and Lean stub
//! generation.

use crate::json::Json;
use crate::sha256::sha256_hex;
use crate::{LabError, LabResult};
use std::collections::{BTreeSet, HashMap};

pub const DICTIONARY_SCOPE: &str = "three blocks per axis, four distinct signed terms";
pub const SEPARATOR_LENGTH: usize = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TermKind {
    Short,
    I,
    Ii,
}

impl TermKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TermKind::Short => "short",
            TermKind::I => "I",
            TermKind::Ii => "II",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "short" => Some(TermKind::Short),
            "I" => Some(TermKind::I),
            "II" => Some(TermKind::Ii),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictTerm {
    pub expr: String,
    pub kind: TermKind,
    pub mask: [i8; 9],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignedTerm {
    pub sign: i8,
    pub expr: String,
    pub kind: TermKind,
}

pub type Cover = Vec<SignedTerm>;

fn blocks(total: &str, first: &str, second: &str) -> Vec<((u8, u8), String)> {
    vec![
        ((0, 1), first.to_string()),
        ((0, 2), second.to_string()),
        ((1, 2), format!("({second}-{first})")),
        ((1, 3), format!("({total}-{first})")),
        ((2, 3), format!("({total}-{second})")),
        ((0, 3), total.to_string()),
    ]
}

/// Exact 23-term dictionary in the same iteration order as the Python pilot.
pub fn build_dictionary() -> Vec<DictTerm> {
    let x_blocks = blocks("m", "u", "w");
    let y_blocks = blocks("l", "v", "t");
    let mut terms = Vec::new();
    for ((i, j), x) in &x_blocks {
        for ((k, h), y) in &y_blocks {
            let (kind, expr) = if *j - *i == 3 && *h < 3 {
                (TermKind::Short, y.clone())
            } else if *h - *k == 3 && *j < 3 {
                (TermKind::I, format!("{x}*g"))
            } else if *j < 3 && *h < 3 {
                (TermKind::I, format!("{x}*{y}*z"))
            } else if *i > 0 && *k > 0 {
                (TermKind::Ii, format!("{x}*{y}*z"))
            } else {
                continue;
            };
            let mut mask = [0i8; 9];
            for r in 0..3u8 {
                for s in 0..3u8 {
                    mask[(r * 3 + s) as usize] = i8::from(*i <= r && r < *j && *k <= s && s < *h);
                }
            }
            terms.push(DictTerm { expr, kind, mask });
        }
    }
    terms
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct PairTerm(usize, i8);

fn key_for(left: &DictTerm, right: &DictTerm, p: i8, q: i8) -> [i8; 9] {
    let mut key = [0i8; 9];
    for index in 0..9 {
        key[index] = p * left.mask[index] + q * right.mask[index];
    }
    key
}

/// Meet-in-the-middle search for four distinct signed terms whose masks sum to
/// the all-ones target. Preserves the Python prototype's cover order.
pub fn search_covers(terms: &[DictTerm]) -> Vec<Cover> {
    let mut order: Vec<[i8; 9]> = Vec::new();
    let mut pairs: HashMap<[i8; 9], Vec<(PairTerm, PairTerm)>> = HashMap::new();
    for a in 0..terms.len() {
        for b in (a + 1)..terms.len() {
            for p in [1i8, -1i8] {
                for q in [1i8, -1i8] {
                    let key = key_for(&terms[a], &terms[b], p, q);
                    if !pairs.contains_key(&key) {
                        order.push(key);
                    }
                    pairs
                        .entry(key)
                        .or_default()
                        .push((PairTerm(a, p), PairTerm(b, q)));
                }
            }
        }
    }
    let mut covers = Vec::new();
    for key in &order {
        let complement = key.map(|value| 1 - value);
        let Some(right_list) = pairs.get(&complement) else {
            continue;
        };
        let left_list = &pairs[key];
        for left in left_list {
            for right in right_list {
                if left.1 .0 >= right.0 .0 {
                    continue;
                }
                let mut cover = Vec::with_capacity(4);
                for (index, sign) in [
                    (left.0 .0, left.0 .1),
                    (left.1 .0, left.1 .1),
                    (right.0 .0, right.0 .1),
                    (right.1 .0, right.1 .1),
                ] {
                    let term = &terms[index];
                    cover.push(SignedTerm {
                        sign,
                        expr: term.expr.clone(),
                        kind: term.kind,
                    });
                }
                covers.push(cover);
            }
        }
    }
    covers
}

fn translate(expr: &str, from: char, to: char) -> String {
    expr.chars()
        .map(|ch| if ch == from { to } else { ch })
        .collect()
}

/// Canonical family signature: if a truncation variable is unused, rename the
/// longer variable (`w -> u`, `t -> v`), then sort the four signed terms.
pub fn canonical_family_terms(cover: &Cover) -> Vec<(i8, String, TermKind)> {
    let used: String = cover.iter().map(|term| term.expr.as_str()).collect();
    let mut w_to_u = false;
    let mut t_to_v = false;
    if !used.contains('u') {
        w_to_u = true;
    }
    if !used.contains('v') {
        t_to_v = true;
    }
    let mut canonical: Vec<(i8, String, TermKind)> = cover
        .iter()
        .map(|term| {
            let mut expr = term.expr.clone();
            if w_to_u {
                expr = translate(&expr, 'w', 'u');
            }
            if t_to_v {
                expr = translate(&expr, 't', 'v');
            }
            (term.sign, expr, term.kind)
        })
        .collect();
    canonical.sort();
    canonical
}

/// Stable hash-based family identifier.
pub fn family_id(cover: &Cover) -> String {
    let canonical = canonical_family_terms(cover);
    let mut payload = String::new();
    for (sign, expr, kind) in canonical {
        payload.push_str(&format!("{sign}:{expr}:{};", kind.as_str()));
    }
    let digest = sha256_hex(payload.as_bytes());
    format!("parity725-{}", &digest[..16])
}

pub fn family_groups(covers: &[Cover]) -> Vec<(String, Vec<usize>)> {
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    for (index, cover) in covers.iter().enumerate() {
        let id = family_id(cover);
        if let Some(slot) = groups.iter_mut().find(|(existing, _)| *existing == id) {
            slot.1.push(index);
        } else {
            groups.push((id, vec![index]));
        }
    }
    groups
}

pub fn separator_vector() -> Vec<i64> {
    vec![0, 0, 0, 0, 0, 0, 0, 0, 1]
}

pub fn target_vector() -> Vec<i64> {
    vec![1; SEPARATOR_LENGTH]
}

fn dot_integer(left: &[i64], right: &[i64]) -> LabResult<i64> {
    if left.len() != right.len() {
        return Err(LabError::Invalid("vector length mismatch".into()));
    }
    let mut total: i128 = 0;
    for (a, b) in left.iter().zip(right) {
        let product = i128::from(*a)
            .checked_mul(i128::from(*b))
            .ok_or_else(|| LabError::Invalid("integer certificate dot product overflow".into()))?;
        total = total
            .checked_add(product)
            .ok_or_else(|| LabError::Invalid("integer certificate dot product overflow".into()))?;
        if total > i128::from(i64::MAX) || total < i128::from(i64::MIN) {
            return Err(LabError::Invalid(
                "integer certificate dot product overflow".into(),
            ));
        }
    }
    Ok(total as i64)
}

/// Exact integer verification of the separator certificate:
/// `y · a == 0` for every non-II dictionary term and `y · target == 1`.
pub fn verify_separator(terms: &[DictTerm], target: &[i64], separator: &[i64]) -> LabResult<()> {
    if target.len() != SEPARATOR_LENGTH || separator.len() != SEPARATOR_LENGTH {
        return Err(LabError::Invalid(
            "separator certificate must have 9 entries".into(),
        ));
    }
    for term in terms {
        if term.kind == TermKind::Ii {
            continue;
        }
        let mask: Vec<i64> = term.mask.iter().map(|value| i64::from(*value)).collect();
        if dot_integer(separator, &mask)? != 0 {
            return Err(LabError::Invalid(format!(
                "separator does not annihilate non-II term {}",
                term.expr
            )));
        }
    }
    if dot_integer(separator, target)? != 1 {
        return Err(LabError::Invalid(
            "separator does not evaluate to 1 on the target".into(),
        ));
    }
    Ok(())
}

/// JSON dictionary/audit document isomorphic to the prototype `audit.json`.
pub fn build_audit_json(terms: &[DictTerm], covers: &[Cover]) -> Json {
    let dictionary = terms
        .iter()
        .map(|term| {
            Json::Array(vec![
                Json::String(term.expr.clone()),
                Json::String(term.kind.as_str().to_string()),
                Json::Array(
                    term.mask
                        .iter()
                        .map(|value| Json::Int(i64::from(*value)))
                        .collect(),
                ),
            ])
        })
        .collect();
    let families: Vec<Json> = family_groups(covers)
        .into_iter()
        .map(|(_, indices)| {
            Json::Array(
                indices
                    .into_iter()
                    .map(|index| Json::Int(index as i64))
                    .collect(),
            )
        })
        .collect();
    Json::object(vec![
        ("dictionary", Json::Array(dictionary)),
        (
            "target",
            Json::Array(target_vector().into_iter().map(Json::Int).collect()),
        ),
        (
            "separator",
            Json::Array(separator_vector().into_iter().map(Json::Int).collect()),
        ),
        ("families", Json::Array(families)),
        ("scope", Json::String(DICTIONARY_SCOPE.to_string())),
    ])
}

fn rhs_for_cover(cover: &Cover) -> String {
    let mut rhs = String::from("0");
    for term in cover {
        let operator = if term.sign == 1 { " + " } else { " - " };
        rhs.push_str(operator);
        rhs.push_str(&term.expr);
    }
    rhs
}

/// Generates the same `Covers.lean` abstract commutative-ring certificate as
/// the #725 pilot (for import into downstream Lean verification).
pub fn generate_lean_stub(covers: &[Cover]) -> String {
    let mut lines: Vec<String> = vec!["import Std".to_string(), "namespace Parity725".to_string()];
    for (index, cover) in covers.iter().enumerate() {
        let rhs = rhs_for_cover(cover);
        let cuts: Vec<&str> = ["u", "w", "v", "t"]
            .iter()
            .copied()
            .filter(|symbol| rhs.contains(symbol))
            .collect();
        let cuts_joined = cuts.join(" ");
        lines.push(format!(
            "theorem cover{index} {{R : Type}} [Lean.Grind.CommRing R]"
        ));
        lines.push(format!(
            "    (m l z g {cuts_joined} : R) (inv : m*z = 1) (log_eq : g = z*l) :"
        ));
        lines.push(format!("    l = {rhs} := by"));
        lines.push("  grind".to_string());
        lines.push(format!("#print axioms cover{index}"));
    }
    lines.push("end Parity725".to_string());
    lines.push(String::new());
    // The #725 pilot file was produced on Windows and is hashed byte-for-byte
    // with CRLF line endings (`8cae31bc...`); preserve those bytes here.
    lines.join("\r\n")
}

fn signed_terms_json(cover: &Cover) -> Json {
    Json::Array(
        cover
            .iter()
            .map(|term| {
                Json::Array(vec![
                    Json::Int(i64::from(term.sign)),
                    Json::String(term.expr.clone()),
                    Json::String(term.kind.as_str().to_string()),
                ])
            })
            .collect(),
    )
}

/// JSON records isomorphic to the prototype `index.json` formula records,
/// enriched with the stable `family_id`.
pub fn build_formula_records(covers: &[Cover], lean_stub: &str) -> Json {
    let digest = sha256_hex(lean_stub.as_bytes());
    let records: Vec<Json> = covers
        .iter()
        .enumerate()
        .map(|(index, cover)| {
            let tags: BTreeSet<String> = cover
                .iter()
                .map(|term| term.kind.as_str().to_string())
                .collect();
            Json::object(vec![
                ("id", Json::String(format!("Parity725.cover{index}"))),
                ("terms", signed_terms_json(cover)),
                ("sha256", Json::String(digest.clone())),
                (
                    "tags",
                    Json::Array(tags.into_iter().map(Json::String).collect()),
                ),
                (
                    "status",
                    Json::String("Lean abstract ring identity".to_string()),
                ),
                (
                    "missing",
                    Json::String(
                        "Dirichlet convolution instantiation and uniform reflected estimates"
                            .to_string(),
                    ),
                ),
                ("reuse_mode", Json::String("research_reference".to_string())),
                ("family_id", Json::String(family_id(cover))),
            ])
        })
        .collect();
    Json::Array(records)
}

/// Optional index-search helper matching the prototype `lab.py --find`.
pub fn find_formula_records(records: &Json, needle: &str) -> Vec<Json> {
    let mut out = Vec::new();
    if let Json::Array(items) = records {
        for record in items {
            let id_matches = record.get("id").and_then(Json::as_str) == Some(needle);
            let tag_matches = record
                .get("tags")
                .and_then(Json::as_array)
                .is_some_and(|tags| tags.iter().any(|tag| tag.as_str() == Some(needle)));
            if id_matches || tag_matches {
                out.push(record.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::Json;
    use std::fs;
    use std::path::Path;

    fn fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(name);
        fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
    }

    #[test]
    fn dictionary_search_and_family_dedup_match_the_pilot() {
        let terms = build_dictionary();
        assert_eq!(terms.len(), 23);
        let covers = search_covers(&terms);
        assert_eq!(covers.len(), 4);
        assert_eq!(covers[0][0].expr, "u*v*z");
        assert_eq!(covers[0][0].sign, -1);
        assert_eq!(covers[0][1].expr, "u*g");
        assert_eq!(covers[0][2].kind, TermKind::Ii);
        assert_eq!(covers[0][3].expr, "v");
        assert_eq!(covers[1][3].expr, "t");
        assert_eq!(covers[2][0].expr, "w*v*z");
        assert_eq!(covers[3][0].expr, "w*t*z");

        let groups = family_groups(&covers);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].1, vec![0, 1, 2, 3]);
        let first_id = family_id(&covers[0]);
        for cover in &covers {
            assert_eq!(family_id(cover), first_id);
        }
        assert_eq!(first_id.len(), "parity725-".len() + 16);
    }

    #[test]
    fn audit_json_matches_the_checked_in_fixture() {
        let terms = build_dictionary();
        let covers = search_covers(&terms);
        let actual = build_audit_json(&terms, &covers);
        let expected = Json::parse(&fixture("parity725_audit.json")).unwrap();
        assert_eq!(actual, expected);
        verify_separator(&terms, &target_vector(), &separator_vector()).unwrap();
        let mut bad_separator = separator_vector();
        bad_separator[8] = 0;
        assert!(verify_separator(&terms, &target_vector(), &bad_separator).is_err());
        let mut bad_term = terms.clone();
        bad_term[0].mask[8] = 1;
        assert!(verify_separator(&bad_term, &target_vector(), &separator_vector()).is_err());
    }

    #[test]
    fn generated_lean_stub_matches_the_pilot_file_and_index_hash() {
        let terms = build_dictionary();
        let covers = search_covers(&terms);
        let stub = generate_lean_stub(&covers);
        let expected = fixture("Covers.lean").replace("\r\n", "\n");
        assert_eq!(stub.replace("\r\n", "\n"), expected);
        assert!(stub.contains("\r\n"));
        let digest = sha256_hex(stub.as_bytes());
        assert_eq!(
            digest,
            "8cae31bc772bab69c481a127684449990166c384300cfefa8156718b0e4f9801"
        );
        let records = build_formula_records(&covers, &stub);
        let index_fixture = Json::parse(&fixture("parity725_index.json")).unwrap();
        let first = &index_fixture.as_array().unwrap()[0];
        assert_eq!(
            first.get("sha256").and_then(Json::as_str),
            Some(digest.as_str())
        );
        let records_array = records.as_array().unwrap();
        assert_eq!(records_array.len(), 4);
        assert_eq!(records_array[0].get("terms"), first.get("terms"));
        let found = find_formula_records(&records, "II");
        assert_eq!(found.len(), 4);
        let found_by_id = find_formula_records(&records, "Parity725.cover2");
        assert_eq!(found_by_id.len(), 1);
    }
}
