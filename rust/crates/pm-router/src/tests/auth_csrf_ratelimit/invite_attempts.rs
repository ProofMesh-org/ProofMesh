fn ipv6_peer(index: usize) -> Option<IpAddr> {
    let hi = ((index >> 16) & 0xffff) as u16;
    let lo = (index & 0xffff) as u16;
    Some(IpAddr::V6(Ipv6Addr::new(
        0x2001, 0x0db8, 0, 0, 0, 0, hi, lo,
    )))
}

#[test]
fn invite_attempts_enforces_per_ip_limit_and_window_reset() {
    let mut attempts = InviteAttempts::default();
    let start = Instant::now();
    let peer = Some("198.51.100.42".parse().unwrap());
    for _ in 0..PEER_ATTEMPTS {
        assert!(attempts.allow(peer, start));
    }
    assert!(!attempts.allow(peer, start + Duration::from_secs(59)));
    assert!(attempts.allow(peer, start + Duration::from_secs(60)));
}

#[test]
fn invite_attempts_caps_tracked_peers_and_shares_overflow_bucket() {
    let mut attempts = InviteAttempts::default();
    let now = Instant::now();

    // Fill the table to MAX_TRACKED_PEERS distinct IPs.
    for i in 1..=MAX_TRACKED_PEERS {
        assert!(attempts.allow(ipv6_peer(i), now), "peer {i} must fit");
    }
    assert_eq!(attempts.tracked_peer_count(), MAX_TRACKED_PEERS);
    assert_eq!(attempts.bucket_count(), MAX_TRACKED_PEERS);

    // An already-tracked IP keeps its own full per-peer budget without spilling.
    let existing = ipv6_peer(1);
    for _ in 1..PEER_ATTEMPTS {
        assert!(attempts.allow(existing, now));
    }
    assert!(!attempts.allow(existing, now));

    // Unseen peers past MAX_TRACKED_PEERS share a single bounded overflow bucket.
    for j in 0..PEER_ATTEMPTS {
        let unseen = ipv6_peer(MAX_TRACKED_PEERS + 1 + j);
        assert!(
            attempts.allow(unseen, now),
            "overflow attempt {j} within cap must pass"
        );
    }
    for j in PEER_ATTEMPTS..(PEER_ATTEMPTS + 50) {
        let unseen = ipv6_peer(MAX_TRACKED_PEERS + 1 + j);
        assert!(
            !attempts.allow(unseen, now),
            "overflow attempt {j} beyond cap must be rejected"
        );
    }
    assert_eq!(attempts.tracked_peer_count(), MAX_TRACKED_PEERS);
    assert_eq!(attempts.bucket_count(), MAX_TRACKED_PEERS + 1);

    // Unknown peer bucket stays independent of the overflow bucket.
    for _ in 0..UNKNOWN_PEER_ATTEMPTS {
        assert!(attempts.allow(None, now));
    }
    assert!(!attempts.allow(None, now));
    assert_eq!(attempts.bucket_count(), MAX_TRACKED_PEERS + 2);

    // After the 60 s window expires, buckets drain and new peers get dedicated slots again.
    let later = now + Duration::from_secs(60);
    let fresh = ipv6_peer(MAX_TRACKED_PEERS + 10_000);
    assert!(attempts.allow(fresh, later));
    assert_eq!(attempts.tracked_peer_count(), 1);
    assert_eq!(attempts.bucket_count(), 1);
}

#[test]
fn allow_attempt_recovers_from_poisoned_mutex() {
    let app_state = state();
    let lock = Arc::clone(&app_state.invite_attempts);
    let handle = std::thread::spawn(move || {
        let _guard = lock.lock().unwrap();
        panic!("simulated mutex poison");
    });
    assert!(handle.join().is_err());

    let req = Request::builder()
        .uri("/auth/github/start")
        .body(Body::empty())
        .unwrap();
    assert!(allow_attempt(&app_state, &req));
}
