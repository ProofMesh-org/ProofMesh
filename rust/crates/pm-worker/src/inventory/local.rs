//! Lake metadata, module validation and Python-compatible environment identity.
use super::{identifier, lower_hex};
use crate::Error;
use pm_domain::MAX_STAGED_INVENTORY_BYTES;
use pm_executor::guard::MAX_PROOF_BYTES;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write;

/// A completed Lake scan. Supply the scanner's sorted extension lists, with
/// Mathlib reported separately. Keep unmeasured lists absent, even when the
/// other list is present. An empty build list means builds were measured.
#[derive(Clone, Copy, Default)]
pub struct LocalInventory<'a> {
    pub toolchain: Option<&'a str>,
    pub mathlib_rev: Option<&'a str>,
    pub mathlib_available: Option<bool>,
    pub modules: Option<&'a [String]>,
    pub module_builds: Option<&'a [String]>,
}

pub(super) fn valid_module(name: &str) -> bool {
    name.len() <= MAX_PROOF_BYTES
        && name.split('.').all(|part| {
            let mut bytes = part.bytes();
            bytes.next().is_some_and(|b| b.is_ascii_alphabetic())
                && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
}

pub(super) fn valid_build(reference: &str) -> bool {
    reference
        .split_once('@')
        .is_some_and(|(name, digest)| valid_module(name) && lower_hex(digest, 64))
}

/// Python json.dumps uses ASCII escapes (including UTF-16 surrogate pairs).
/// Only the two metadata strings can contain non-ASCII characters.
fn python_metadata(value: Option<&str>) -> String {
    let mut encoded = String::new();
    for unit in json!(value).to_string().encode_utf16() {
        if unit < 0x7f {
            encoded.push(unit as u8 as char);
        } else {
            write!(encoded, "\\u{unit:04x}").unwrap();
        }
    }
    encoded
}

impl LocalInventory<'_> {
    /// Match verifier_inventory.inventory_environment_id before any mirroring
    /// or paging. The scanner supplies the lists in their original sorted order.
    pub fn environment_id(&self) -> Result<String, Error> {
        for text in [self.toolchain, self.mathlib_rev].into_iter().flatten() {
            if text.chars().count() > 256 || text.chars().any(char::is_control) {
                return Err(Error::InvalidInventory);
            }
        }
        let mut hash = Sha256::new();
        hash.update(format!(
            "[{}, {}",
            python_metadata(self.toolchain),
            python_metadata(self.mathlib_rev)
        ));
        for (items, builds) in [(self.module_builds, true), (self.modules, false)] {
            let Some(items) = items else {
                hash.update(b", null");
                continue;
            };
            hash.update(b", [");
            let valid = if builds { valid_build } else { valid_module };
            for (index, item) in items.iter().enumerate() {
                if !valid(item) {
                    return Err(Error::InvalidInventory);
                }
                // Both grammars are ASCII and need no JSON escaping.
                if index != 0 {
                    hash.update(b", ");
                }
                hash.update(b"\"");
                hash.update(item.as_bytes());
                hash.update(b"\"");
            }
            hash.update(b"]");
        }
        hash.update(b"]");
        Ok(format!("sha256:{:x}", hash.finalize()))
    }

    pub(super) fn overlay_profile(&self) -> Option<String> {
        let toolchain = self.toolchain?;
        (identifier(toolchain, 128, b"._:/+-")
            && self.mathlib_rev.is_none_or(|rev| lower_hex(rev, 40)))
        .then(|| json!([toolchain, self.mathlib_rev]).to_string())
    }

    pub(super) fn add_to(&self, caps: &mut Value, copies: usize) -> Result<(), Error> {
        // Reject impossible uploads before allocating up to three copies.
        // split() accounts for the remaining separators and per-page framing.
        let mut remaining = MAX_STAGED_INVENTORY_BYTES / copies;
        for list in [self.modules, self.module_builds].into_iter().flatten() {
            if list.len() > crate::MAX_NAMES * usize::from(pm_domain::MAX_INVENTORY_PARTS) {
                return Err(Error::InvalidInventory);
            }
            for item in list {
                remaining = remaining
                    .checked_sub(item.len() + 2)
                    .ok_or(Error::InvalidInventory)?;
            }
        }
        caps["local_environment_id"] = json!(self.environment_id()?);
        caps["toolchain"] = json!(self.toolchain);
        caps["mathlib_rev"] = json!(self.mathlib_rev);
        if let Some(available) = self.mathlib_available {
            caps["mathlib_available"] = json!(available);
        }
        if let Some(names) = self.modules {
            caps["modules"] = json!(names);
        }
        if let Some(builds) = self.module_builds {
            caps["module_builds"] = json!(builds);
        }
        Ok(())
    }
}
