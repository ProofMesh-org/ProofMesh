//! Inventory encoding shared by PostgreSQL and the in-memory worker repository.

use crate::DataError;
use pm_domain::{InventoryBatch, INVENTORY_FIELDS};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};

type Capabilities = Map<String, Value>;

fn decode_error(error: serde_json::Error) -> DataError {
    DataError::Decode(error.to_string())
}

pub(crate) fn parse_page(raw: &str) -> Result<(Capabilities, Option<InventoryBatch>), DataError> {
    let mut caps: Capabilities = serde_json::from_str(raw).map_err(decode_error)?;
    let marker = match caps.remove("inventory_batch") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let batch: InventoryBatch = serde_json::from_value(value).map_err(decode_error)?;
            if !batch.is_valid() {
                return Err(DataError::Conflict(
                    "invalid verifier inventory batch".into(),
                ));
            }
            Some(batch)
        }
    };
    Ok((caps, marker))
}

pub(crate) fn encode_inventory(caps: &Capabilities) -> Result<Vec<u8>, DataError> {
    let fields: BTreeMap<_, _> = INVENTORY_FIELDS
        .into_iter()
        .filter_map(|key| caps.get(key).map(|entries| (key, entries)))
        .collect();
    serde_json::to_vec(&fields).map_err(decode_error)
}

pub(crate) fn merge_inventory<'a>(
    caps: &mut Capabilities,
    pages: impl IntoIterator<Item = &'a [u8]>,
) -> Result<(), DataError> {
    let mut inventory: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for page in pages {
        let fields: BTreeMap<String, Vec<String>> =
            serde_json::from_slice(page).map_err(decode_error)?;
        for (field, entries) in fields {
            if !INVENTORY_FIELDS.contains(&field.as_str()) {
                return Err(DataError::Decode(format!(
                    "unexpected staged inventory field {field}"
                )));
            }
            inventory.entry(field).or_default().extend(entries);
        }
    }
    for (field, names) in inventory {
        caps.insert(
            field,
            Value::Array(names.into_iter().map(Value::String).collect()),
        );
    }
    Ok(())
}

pub(crate) fn stamp_inventory(caps: &mut Capabilities, backend: &str, now: f64) {
    caps.remove("profile_inventory_at");
    let digest = caps
        .get("local_environment_id")
        .and_then(Value::as_str)
        .and_then(|id| id.strip_prefix("sha256:"));
    if backend != "mock"
        && digest.is_some_and(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        && caps.get("modules").is_some_and(Value::is_array)
        && caps.get("module_builds").is_some_and(Value::is_array)
    {
        caps.insert("profile_inventory_at".into(), Value::from(now));
    }
}
