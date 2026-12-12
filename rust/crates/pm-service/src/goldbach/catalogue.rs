//! Read a stable active-ID set before reconciling a desk. No external writes.
use pm_domain::is_goldbach_gap_id;
use serde_json::Value;
use std::{collections::BTreeMap, future::Future};

const PAGE: usize = 100;
#[derive(Debug, PartialEq)]
pub enum ReadError {
    Unavailable,
    RateLimited(f64),
    InvalidPage,
    Duplicate,
    Changed,
    Limit,
}

/// The transport supplies a desk-specific page reader. A failed or cancelled
/// read discards the entire scan. Offset zero is the only safe restart point.
pub async fn active_tasks<F, Fut>(
    mut fetch: F,
    max_tasks: usize,
) -> Result<BTreeMap<String, Value>, ReadError>
where
    F: FnMut(usize, usize) -> Fut,
    Fut: Future<Output = Result<Value, ReadError>>,
{
    let (first, multi) = scan(&mut fetch, max_tasks).await?;
    if !multi {
        return Ok(first);
    }
    let (confirmed, _) = scan(&mut fetch, max_tasks).await?;
    if !first.keys().eq(confirmed.keys()) {
        return Err(ReadError::Changed);
    }
    Ok(confirmed)
}
async fn scan<F, Fut>(
    fetch: &mut F,
    max_tasks: usize,
) -> Result<(BTreeMap<String, Value>, bool), ReadError>
where
    F: FnMut(usize, usize) -> Fut,
    Fut: Future<Output = Result<Value, ReadError>>,
{
    let mut expected = None;
    let mut tasks = BTreeMap::new();
    loop {
        let offset = tasks.len();
        let mut page = fetch(offset, PAGE).await?;
        let total = match page.get("available") {
            None | Some(Value::Null) => None,
            Some(n) => Some(
                n.as_u64()
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or(ReadError::InvalidPage)?,
            ),
        };
        if expected.is_some() && expected != total {
            return Err(ReadError::Changed);
        }
        expected = total;
        let rows = page
            .get_mut("tasks")
            .and_then(Value::as_array_mut)
            .ok_or(ReadError::InvalidPage)?;
        let len = rows.len();
        if len > PAGE
            || offset.saturating_add(len) > max_tasks
            || total.is_some_and(|n| n > max_tasks)
        {
            return Err(ReadError::Limit);
        }
        for row in rows.drain(..) {
            let id = row["id"]
                .as_str()
                .filter(|s| s.len() <= 200 && is_goldbach_gap_id(s))
                .ok_or(ReadError::InvalidPage)?
                .to_owned();
            if tasks.insert(id, row).is_some() {
                return Err(ReadError::Duplicate);
            }
        }
        if let Some(n) = total {
            if tasks.len() > n || (len == 0 && tasks.len() != n) {
                return Err(ReadError::InvalidPage);
            }
            if tasks.len() == n {
                return Ok((tasks, offset > 0));
            }
        } else if len < PAGE {
            return Ok((tasks, offset > 0));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::future::ready;
    #[tokio::test]
    async fn confirm_ids_and_use_second_pass_metadata() {
        let mut pages = [
            json!({"tasks":[{"id":"L-a"}],"available":2}),
            json!({"tasks":[{"id":"L-b"}],"available":2}),
            json!({"tasks":[{"id":"L-b"},{"id":"L-a","claims_closed":true}],"available":2}),
        ]
        .into_iter();
        let mut offsets = Vec::new();
        let rows = active_tasks(
            |offset, limit| {
                assert_eq!(limit, 100);
                offsets.push(offset);
                ready(Ok(pages.next().unwrap()))
            },
            2,
        )
        .await
        .unwrap();
        assert_eq!(offsets, [0, 1, 0]);
        assert_eq!(rows["L-a"]["claims_closed"], true);
    }
    #[tokio::test]
    async fn reject_partial_repeated_or_shifted_pages() {
        for (reply, error) in [
            (
                Err(ReadError::RateLimited(1200.)),
                ReadError::RateLimited(1200.),
            ),
            (Err(ReadError::Unavailable), ReadError::Unavailable),
            (
                Ok(json!({"tasks":[],"available":2})),
                ReadError::InvalidPage,
            ),
            (
                Ok(json!({"tasks":[{"id":"L-a"}],"available":2})),
                ReadError::Duplicate,
            ),
            (Ok(json!({"tasks":[],"available":3})), ReadError::Changed),
            (
                Ok(json!({"tasks":[{"id":"L-b"}],"available":2})),
                ReadError::Changed,
            ),
        ] {
            let mut pages = [
                Ok(json!({"tasks":[{"id":"L-a"}],"available":2})),
                reply,
                Ok(json!({"tasks":[{"id":"L-a"},{"id":"L-c"}],"available":2})),
            ]
            .into_iter();
            assert_eq!(
                active_tasks(|_, _| ready(pages.next().unwrap()), 20).await,
                Err(error)
            );
        }
        for _ in 0..2 {
            assert!(active_tasks(
                |offset, _| {
                    assert_eq!(offset, 0);
                    ready(Ok(json!({"tasks":[]})))
                },
                10
            )
            .await
            .unwrap()
            .is_empty());
        }
        assert_eq!(
            active_tasks(|_, _| ready(Ok(json!({"tasks":[],"available":1000}))), 100).await,
            Err(ReadError::Limit)
        );
    }

    #[tokio::test]
    async fn exact_page_without_total_requires_confirmation_and_bounds_both_passes() {
        let rows: Vec<_> = (0..PAGE)
            .map(|i| json!({"id":format!("L-item{i}")}))
            .collect();
        let full = json!({"tasks":rows});
        let empty = json!({"tasks":[]});
        let extra = json!({"tasks":[{"id":"L-extra"}]});
        for (last, result) in [
            (empty.clone(), Ok(PAGE)),
            (extra.clone(), Err(ReadError::Limit)),
        ] {
            let mut pages = [full.clone(), empty.clone(), full.clone(), last].into_iter();
            let mut offsets = Vec::new();
            let read = active_tasks(
                |offset, limit| {
                    assert_eq!(limit, PAGE);
                    offsets.push(offset);
                    ready(Ok(pages.next().unwrap()))
                },
                PAGE,
            )
            .await;
            assert_eq!(offsets, [0, PAGE, 0, PAGE]);
            assert_eq!(read.map(|rows| rows.len()), result);
        }
        let mut pages = [full, extra].into_iter();
        assert_eq!(
            active_tasks(|_, _| ready(Ok(pages.next().unwrap())), PAGE).await,
            Err(ReadError::Limit)
        );
    }

    #[tokio::test]
    async fn interrupted_confirmation_discards_both_passes() {
        let first = json!({"tasks":[{"id":"L-a"}],"available":2});
        let second = json!({"tasks":[{"id":"L-b"}],"available":2});
        let mut pages = [
            Ok(first.clone()),
            Ok(second),
            Ok(first),
            Err(ReadError::RateLimited(1200.)),
        ]
        .into_iter();
        let mut offsets = Vec::new();
        assert_eq!(
            active_tasks(
                |offset, _| {
                    offsets.push(offset);
                    ready(pages.next().unwrap())
                },
                2
            )
            .await,
            Err(ReadError::RateLimited(1200.))
        );
        assert_eq!(offsets, [0, 1, 0, 1]);
        let restarted = active_tasks(
            |offset, _| {
                assert_eq!(offset, 0);
                ready(Ok(json!({"tasks":[{"id":"L-fresh"}]})))
            },
            2,
        )
        .await
        .unwrap();
        assert_eq!(restarted.into_keys().collect::<Vec<_>>(), ["L-fresh"]);
    }
}
