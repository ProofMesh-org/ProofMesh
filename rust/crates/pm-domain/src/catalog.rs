//! Opt-in Web task directory. Legacy callers still use TaskQuery directly.
use crate::{DomainError, TaskQuery};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogSort {
    Recent,
    LeasedAsc,
    LeasedDesc,
}

#[derive(Debug, Clone)]
pub struct CatalogQuery {
    pub flags: TaskQuery,
    pub page: u32,
    pub limit: u32,
    pub status: Option<String>,
    pub q: String,
    pub attention: bool,
    pub leased: bool,
    pub sort: CatalogSort,
}

impl CatalogQuery {
    pub fn parse(pairs: &[(String, String)]) -> Result<Self, DomainError> {
        let invalid = || DomainError::BadRequest("invalid task catalog query".into());
        let mut query = Self {
            flags: TaskQuery::default(),
            page: 1,
            limit: 10,
            status: None,
            q: String::new(),
            attention: false,
            leased: false,
            sort: CatalogSort::Recent,
        };
        let mut seen = HashSet::new();
        let mut flags = Vec::new();
        for (key, value) in pairs {
            if !seen.insert(key.as_str()) {
                return Err(invalid());
            }
            let raw = value.as_str();
            match key.as_str() {
                "view" if raw == "catalog" => (),
                "ready_only" | "managed_only" => flags.push((key.as_str(), raw)),
                "page" => query.page = raw.parse().map_err(|_| invalid())?,
                "limit" => query.limit = raw.parse().map_err(|_| invalid())?,
                "q" if raw.len() <= 512 && !raw.contains('\0') => {
                    query.q = raw.trim().to_lowercase()
                }
                "status" => match raw {
                    "ALL" => (),
                    "ACTIVE" | "MERGED" | "MERGE_FAILED" | "ARCHIVED" | "NEEDS_REPLAN"
                    | "PENDING_PROPOSALS" => query.status = Some(value.clone()),
                    _ => return Err(invalid()),
                },
                "attention" | "leased" if matches!(raw, "1" | "0") => {
                    if key == "attention" {
                        query.attention = raw == "1";
                    } else {
                        query.leased = raw == "1";
                    }
                }
                "sort" => {
                    query.sort = match raw {
                        "recent" => CatalogSort::Recent,
                        "leased-asc" => CatalogSort::LeasedAsc,
                        "leased-desc" => CatalogSort::LeasedDesc,
                        _ => return Err(invalid()),
                    }
                }
                _ => return Err(invalid()),
            }
        }
        if !seen.contains("view") || query.page == 0 || !(1..=100).contains(&query.limit) {
            return Err(invalid());
        }
        query.flags = TaskQuery::parse(flags)?;
        Ok(query)
    }

    pub fn offset(&self) -> i64 {
        i64::from(self.page - 1) * i64::from(self.limit)
    }
}
