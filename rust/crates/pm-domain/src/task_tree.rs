//! Validated read parameters for the paged workbench. An absent parent means
//! a task-wide search, never a page of orphans.
use crate::DomainError;
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskTreeQuery {
    Overview { include_context: bool },
    Editor,
    Nodes(TreePageQuery),
    Path { node_id: String, limit: i64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreePageQuery {
    pub parent_node_id: Option<String>,
    pub status: String,
    pub q: String,
    pub limit: i64,
    pub after: Option<String>,
}

fn invalid() -> DomainError {
    DomainError::BadRequest("invalid task tree query".into())
}

fn page_limit(raw: &str) -> Result<i64, DomainError> {
    raw.parse()
        .ok()
        .filter(|n| (1..=100).contains(n))
        .ok_or_else(|| DomainError::BadRequest("limit must be an integer from 1 to 100".into()))
}

impl TaskTreeQuery {
    pub fn overview(pairs: &[(String, String)]) -> Result<Self, DomainError> {
        let include_context = match pairs {
            [] => false,
            [(key, value)] if key == "view" && value == "editor" => return Ok(Self::Editor),
            [(key, value)] if key == "include_context" && matches!(value.as_str(), "0" | "1") => {
                value == "1"
            }
            _ => return Err(invalid()),
        };
        Ok(Self::Overview { include_context })
    }

    pub fn path(node_id: String, pairs: &[(String, String)]) -> Result<Self, DomainError> {
        if node_id.is_empty() || node_id.len() > 512 || node_id.contains('\0') {
            return Err(invalid());
        }
        let limit = match pairs {
            [] => 50,
            [(key, value)] if key == "limit" => page_limit(value)?,
            _ => return Err(invalid()),
        };
        Ok(Self::Path { node_id, limit })
    }

    pub fn nodes(pairs: &[(String, String)]) -> Result<Self, DomainError> {
        let mut page = TreePageQuery {
            parent_node_id: None,
            status: "ALL".into(),
            q: String::new(),
            limit: 50,
            after: None,
        };
        let mut seen = HashSet::new();
        for (key, value) in pairs {
            if !seen.insert(key.as_str()) || value.contains('\0') {
                return Err(invalid());
            }
            match key.as_str() {
                "parent_node_id" if !value.is_empty() && value.len() <= 512 => {
                    page.parent_node_id = Some(value.clone());
                }
                "limit" => page.limit = page_limit(value)?,
                "after" if !value.is_empty() && value.len() <= 4096 => {
                    page.after = Some(value.clone());
                }
                "q" if value.chars().count() <= 256 => page.q = value.trim().into(),
                "status"
                    if matches!(
                        value.as_str(),
                        "ALL"
                            | "OPEN"
                            | "LEASED"
                            | "VERIFYING"
                            | "DECOMPOSED"
                            | "VERIFIED"
                            | "NEEDS_REPLAN"
                            | "PAUSED"
                            | "FAILED_HISTORY"
                    ) =>
                {
                    page.status = value.clone()
                }
                _ => return Err(invalid()),
            }
        }
        if page.parent_node_id.is_some() && (seen.contains("q") || seen.contains("status")) {
            return Err(invalid());
        }
        Ok(Self::Nodes(page))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ambiguous_or_unbounded_tree_requests() {
        for pairs in [
            vec![("limit", "0")],
            vec![("limit", "101")],
            vec![("limit", "2"), ("limit", "3")],
            vec![("parent_node_id", "")],
            vec![("parent_node_id", "p"), ("q", "child")],
            vec![("status", "ALL"), ("parent_node_id", "p")],
            vec![("status", "PRUNED")],
            vec![("offset", "1000")],
            vec![("after", "")],
            vec![("q", "bad\0query")],
        ] {
            let pairs: Vec<_> = pairs
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect();
            assert!(TaskTreeQuery::nodes(&pairs).is_err(), "{pairs:?}");
        }
        assert!(TaskTreeQuery::nodes(&[("q".into(), "题".repeat(257))]).is_err());
        assert!(TaskTreeQuery::nodes(&[("q".into(), "题".repeat(256))]).is_ok());
        assert!(TaskTreeQuery::overview(&[("include_proofs".into(), "1".into())]).is_err());
        assert!(TaskTreeQuery::path("n".into(), &[("limit".into(), "101".into())]).is_err());
    }
}
