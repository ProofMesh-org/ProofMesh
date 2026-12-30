use super::{
    Bucket, Ledger, Member, Principal, Query, Totals, TrafficMode, MAX_MEMBERS, MAX_PUBLIC_IPS,
    PUBLIC_IDLE,
};
use std::time::Instant;

impl Bucket {
    pub(super) fn new(now: Instant, rate: u32, seconds: u32) -> Self {
        let rate = f64::from(rate);
        let capacity = rate * f64::from(seconds);
        Self {
            updated: now,
            tokens: capacity,
            capacity,
            rate,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.updated).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.rate).min(self.capacity);
        self.updated = now;
    }

    fn burst_cost(&self, cost: u64) -> f64 {
        (cost as f64).min(self.capacity)
    }

    pub(super) fn wait(&mut self, now: Instant, cost: u64) -> f64 {
        self.refill(now);
        // An oversized response requires a full bucket to start.
        (self.burst_cost(cost) - self.tokens).max(0.0) / self.rate
    }
}

impl Member {
    fn idle_and_replenished(&self, now: Instant) -> bool {
        [&self.bytes, &self.requests].iter().all(|bucket| {
            let elapsed = now.saturating_duration_since(bucket.updated);
            elapsed >= PUBLIC_IDLE
                && bucket.tokens + elapsed.as_secs_f64() * bucket.rate >= bucket.capacity
        })
    }
}

impl Ledger {
    fn bounded_principal(&mut self, id: Principal, now: Instant) -> Principal {
        match id {
            Principal::PublicIp(_)
                if self.public_count >= MAX_PUBLIC_IPS && !self.members.contains_key(&id) =>
            {
                // Throttle full-table scans under a flood of new addresses.
                if now.saturating_duration_since(self.last_sweep) >= PUBLIC_IDLE {
                    self.last_sweep = now;
                    self.members.retain(|key, member| {
                        if matches!(key, Principal::PublicIp(_)) && member.idle_and_replenished(now)
                        {
                            self.public_count -= 1;
                            return false;
                        }
                        true
                    });
                }
                if self.public_count >= MAX_PUBLIC_IPS {
                    return Principal::PublicOverflow;
                }
                id
            }
            Principal::Member(_)
                if self.member_count >= MAX_MEMBERS && !self.members.contains_key(&id) =>
            {
                Principal::Overflow
            }
            _ => id,
        }
    }

    fn budget(&mut self, id: &Principal, now: Instant) -> &mut Member {
        self.members.entry(id.clone()).or_insert_with(|| {
            match id {
                Principal::PublicIp(_) => self.public_count += 1,
                Principal::Member(_) => self.member_count += 1,
                _ => {}
            }
            Member {
                bytes: Bucket::new(
                    now,
                    self.config.member_bytes_per_sec,
                    self.config.burst_seconds,
                ),
                requests: Bucket::new(now, self.config.requests_per_sec, self.config.burst_seconds),
            }
        })
    }

    pub(super) fn preflight(
        &mut self,
        id: Principal,
        query: Query,
        now: Instant,
        unix: u64,
    ) -> u64 {
        self.advance_day(unix);
        let id = self.bounded_principal(id, now);
        // A new principal starts full. Successful preflight never reserves a slot.
        // The response might be a 304. Only outstanding debt blocks it here.
        let mut wait = self.global.wait(now, 0);
        if let Some(member) = self.members.get_mut(&id) {
            wait = wait
                .max(member.requests.wait(now, query.cost.into()))
                .max(member.bytes.wait(now, 0));
        }
        if self.config.daily_bytes > 0 && self.used >= self.config.daily_bytes {
            wait = wait.max((86400 - unix % 86400) as f64);
        }
        if wait > 0.0 {
            // Bound named metric keys even when shared budgets reject first.
            if matches!(id, Principal::Member(_)) {
                self.budget(&id, now);
            }
            let totals = self.counts(&id, query);
            totals.queries += 1;
            totals.exceeded += 1;
            totals.rejected += 1;
        }
        wait.ceil() as u64
    }

    fn advance_day(&mut self, unix: u64) {
        if unix / 86400 > self.day {
            self.day = unix / 86400;
            self.used = 0;
        }
    }

    pub(super) fn record_frame(
        &mut self,
        id: &Principal,
        query: Query,
        bytes: u64,
        admitted: bool,
        now: Instant,
        unix: u64,
    ) {
        // A stream can sit idle or span midnight after its admission.
        self.advance_day(unix);
        // An idle stream may outlive its IP slot. Resolve it against the
        // current bound again before charging the next frame.
        let id = self.bounded_principal(id.clone(), now);
        let member = self.budget(&id, now);
        member.bytes.refill(now);
        if admitted {
            member.bytes.tokens -= bytes as f64;
        }
        self.global.refill(now);
        self.counts(&id, query).bytes += bytes;
        if admitted {
            self.record_egress(bytes);
        }
    }

    pub(super) fn charge(
        &mut self,
        id: Principal,
        query: Query,
        size: Option<u64>,
        now: Instant,
        unix: u64,
    ) -> (Principal, u64, bool) {
        self.advance_day(unix);
        let id = self.bounded_principal(id, now);
        // Unknown-length responses still require positive credit to start.
        let bytes = size.unwrap_or(1);
        let member = self.budget(&id, now);
        let mut wait = member.requests.wait(now, query.cost.into());
        // HEAD and 304 still spend request units, even when a previous
        // response left the byte buckets in debt or exceeded the daily cap.
        if bytes > 0 {
            wait = wait
                .max(member.bytes.wait(now, bytes))
                .max(self.global.wait(now, bytes));
            if self.config.daily_bytes > 0
                && self.used.saturating_add(bytes) > self.config.daily_bytes
            {
                wait = wait.max((86400 - unix % 86400) as f64);
            }
        }
        let enforce = self.config.mode == TrafficMode::Enforce;
        let totals = self.counts(&id, query);
        totals.queries += 1;
        let admitted = wait == 0.0;
        if !admitted {
            totals.exceeded += 1;
            if enforce {
                totals.rejected += 1;
                return (id, wait.ceil() as u64, false);
            }
        }
        let bytes = size.unwrap_or(0);
        totals.bytes += bytes;
        if admitted {
            let member = self.members.get_mut(&id).unwrap();
            member.requests.tokens -= f64::from(query.cost);
            // Match the per-principal admission cost. A known oversized body
            // drains a full burst without blocking small reads on byte debt.
            member.bytes.tokens -= member.bytes.burst_cost(bytes);
            self.record_egress(bytes);
        }
        (id, wait.ceil() as u64, admitted)
    }

    fn counts(&mut self, id: &Principal, query: Query) -> &mut Totals {
        self.totals
            .entry(id.labels())
            .or_default()
            .entry(query.name)
            .or_default()
    }

    fn record_egress(&mut self, bytes: u64) {
        // Shared bandwidth and daily budget use the full serialized size,
        // regardless of caching or downstream compression.
        self.global.tokens -= bytes as f64;
        self.used = self.used.saturating_add(bytes);
    }
}
