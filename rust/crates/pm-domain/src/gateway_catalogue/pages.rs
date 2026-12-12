//! Offset scans expose rows only after confirming a paginated listing by ID.
use super::{index, MergeError};
use serde_json::Value;
use std::collections::BTreeSet;

pub const LIMIT: usize = 100;

/// Keep one scan per desk. Drop it on cancellation or fetch failure, then
/// start at zero. No partial result can advance the durable full-scan cursor.
#[derive(Debug, Default)]
pub struct Scan {
    rows: Vec<Value>,
    ids: BTreeSet<String>,
    total: Option<usize>,
    confirm: Option<BTreeSet<String>>,
}

#[derive(Debug)]
pub enum Step {
    Fetch(Scan),
    Complete(Vec<Value>),
}

impl Scan {
    pub fn offset(&self) -> usize {
        self.rows.len()
    }

    /// Consume the scan so a rejected page cannot leave a reusable partial listing.
    pub fn accept(mut self, offset: usize, mut page: Value) -> Result<Step, MergeError> {
        use MergeError::InvalidSnapshot;
        if offset != self.offset() {
            return Err(InvalidSnapshot);
        }
        let available = match &page["available"] {
            Value::Null => None,
            n => Some(
                usize::try_from(n.as_u64().ok_or(InvalidSnapshot)?).map_err(|_| InvalidSnapshot)?,
            ),
        };
        if self.total.is_some() && self.total != available {
            return Err(InvalidSnapshot);
        }
        self.total = available;
        let rows = page
            .get_mut("tasks")
            .and_then(Value::as_array_mut)
            .ok_or(InvalidSnapshot)?;
        let count = rows.len();
        if count > LIMIT {
            return Err(InvalidSnapshot);
        }
        for id in index(rows)?.into_keys() {
            if !self.ids.insert(id.to_owned()) {
                return Err(MergeError::Duplicate);
            }
        }
        self.rows.append(rows);
        let done = match available {
            Some(n) if n < self.offset() || (count == 0 && n > self.offset()) => {
                return Err(InvalidSnapshot)
            }
            Some(n) => n == self.offset(),
            None => count < LIMIT,
        };
        if !done {
            return Ok(Step::Fetch(self));
        }
        if let Some(expected) = self.confirm {
            if expected != self.ids {
                return Err(InvalidSnapshot);
            }
        } else if offset != 0 {
            return Ok(Step::Fetch(Self {
                confirm: Some(self.ids),
                ..Self::default()
            }));
        }
        Ok(Step::Complete(self.rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn next(scan: Scan, page: Value) -> Scan {
        let offset = scan.offset();
        let Step::Fetch(scan) = scan.accept(offset, page).unwrap() else {
            panic!("premature completion")
        };
        scan
    }
    fn first() -> Scan {
        next(
            Scan::default(),
            json!({"available":2,"tasks":[{"id":"L-a"}]}),
        )
    }
    fn confirm() -> Scan {
        next(first(), json!({"available":2,"tasks":[{"id":"L-b"}]}))
    }
    #[test]
    fn second_read_can_reorder_and_refresh_but_not_replace_ids() {
        let scan = confirm();
        assert_eq!(scan.offset(), 0);
        let fresh = json!([{"id":"L-b","points":10},{"id":"L-a"}]);
        let Step::Complete(rows) = scan.accept(0, json!({"tasks":fresh})).unwrap() else {
            panic!()
        };
        assert_eq!(rows, fresh.as_array().unwrap().as_slice());
        assert!(confirm()
            .accept(0, json!({"tasks":[{"id":"L-a"},{"id":"L-c"}]}))
            .is_err());
    }
    #[test]
    fn interruption_duplicates_and_count_drift_never_publish_a_partial_scan() {
        drop(first());
        assert_eq!(Scan::default().offset(), 0);
        assert!(first().accept(0, json!({"tasks":[]})).is_err());
        for page in [
            json!({"tasks":[],"available":2}),
            json!({"tasks":[{"id":"L-a"}],"available":2}),
            json!({"tasks":[{"id":"L-b"}]}),
            json!({"tasks":[{"id":"L-b"}],"available":3}),
        ] {
            assert!(first().accept(1, page).is_err());
        }
        for page in [
            json!({}),
            json!({"tasks":null}),
            json!({"available":false,"tasks":[]}),
            json!({"tasks":[{"id":"L-a"},{"id":"L-a"}]}),
            json!({"tasks":[{"id":"L-a"}],"available":0}),
        ] {
            assert!(Scan::default().accept(0, page).is_err());
        }
    }
    #[test]
    fn missing_count_requires_short_page_and_confirmation_at_exact_limit() {
        let rows: Vec<_> = (0..LIMIT)
            .map(|i| json!({"id":format!("L-item{i}")}))
            .collect();
        let full = json!({"tasks":rows});
        let empty = json!({"tasks":[]});
        let scan = next(Scan::default(), full.clone());
        assert_eq!(scan.offset(), LIMIT);
        let scan = next(next(scan, empty.clone()), full);
        assert!(matches!(scan.accept(LIMIT,empty),Ok(Step::Complete(v)) if v==rows));
        for _ in 0..3 {
            assert!(
                matches!(Scan::default().accept(0,json!({"tasks":[],"available":0})),Ok(Step::Complete(v)) if v.is_empty())
            );
        }
    }
}
