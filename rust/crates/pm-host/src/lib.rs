//! Host adapters for local archives.
#[cfg(unix)]
pub mod archive;
#[cfg(test)]
#[path = "../tests/common/test_schema.rs"]
pub(crate) mod test_schema;
