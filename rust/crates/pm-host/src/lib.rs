//! Host adapters for local archives and gateway reconciliation.
#[cfg(unix)]
pub mod archive;
pub mod gateway_scan;
#[cfg(unix)]
pub mod gateway_status;
#[cfg(unix)]
pub mod host_sync;
pub mod proofmesh_report;

#[cfg(unix)]
pub mod gateway_dispatch;

#[cfg(test)]
#[path = "../tests/common/test_schema.rs"]
pub(crate) mod test_schema;
