//! Serialize creation of globally unique node IDs that row locks cannot yet cover.
use crate::DataError;
use pm_domain::ChildNodeSpec;
use sha2::{Digest, Sha256};
use sqlx::PgConnection;

fn lock_keys(children: &[ChildNodeSpec]) -> Vec<i32> {
    // Order the actual advisory keys. A hash collision can then only serialize
    // unrelated children, never reverse the lock order of overlapping batches.
    let mut keys: Vec<_> = children
        .iter()
        .map(|child| {
            let hash = Sha256::digest(child.node_id.as_bytes());
            i32::from_be_bytes(hash[..4].try_into().unwrap())
        })
        .collect();
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// Call inside the writing transaction after any lease gates and before
/// locking existing nodes or tasks. Keep the caller's INSERT order intact.
pub(in crate::repo) async fn lock_new_child_ids(
    db: &mut PgConnection,
    children: &[ChildNodeSpec],
) -> Result<(), DataError> {
    if !children.is_empty() {
        // unnest emits the array in storage order. The class is shared across
        // tasks in this schema and separate from the member quota lock.
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtext('pm_new_child:' || current_schema()), k)
             FROM unnest($1::int[]) AS keys(k)",
        )
        .bind(lock_keys(children))
        .execute(db)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_lock_keys_are_sorted_unique_and_independent_of_request_order() {
        let child = |id: &str| ChildNodeSpec {
            node_id: id.into(),
            ..Default::default()
        };
        let keys = lock_keys(&[child("Y"), child("X"), child("Y")]);
        assert_eq!(keys.len(), 2);
        assert!(keys[0] < keys[1]);
        assert_eq!(keys, lock_keys(&[child("X"), child("Y")]));
        assert!(lock_keys(&[]).is_empty());
    }
}
