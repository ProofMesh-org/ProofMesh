//! Regression tests for `InviteAttempts` global tracking cap / poison recovery
//! and Cookie `same_origin` CSRF enforcement on write routes.

use super::*;
use crate::routes::account::{
    allow_attempt, InviteAttempts, MAX_TRACKED_PEERS, PEER_ATTEMPTS, UNKNOWN_PEER_ATTEMPTS,
};
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

// Keep the existing test paths and CsrfWebFlow visible to sibling tests.
include!("stubs.rs");
include!("invite_attempts.rs");
include!("csrf_and_policy.rs");
