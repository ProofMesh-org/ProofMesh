//! PostgreSQL-backed GitHub Device Flow (`C-021`, migration 0034). GitHub's
//! upstream device code never leaves the Host; the CLI receives a random handle
//! whose SHA-256 digest keys `github_device_flows` across restarts and replicas.

mod client;
mod flow;
#[cfg(test)]
mod tests;

use super::GitHubProfile;

pub struct DeviceGrant {
    pub device_code: String,
    pub user_code: String,
    pub expires_in: u64,
    pub interval: u64,
}

pub enum Exchange {
    Pending,
    SlowDown,
    Approved(GitHubProfile),
    Denied,
}
