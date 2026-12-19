//! Blocking transport for a dedicated Worker thread. No automatic POST replay.
mod probe;
pub use probe::probe_loopback;

use crate::{
    lease::{Lease, State},
    recovery::{CompletionJournal, PendingCompletion, Reservation},
    Error, Registration,
};
use reqwest::{
    blocking::Client,
    header::{HeaderValue, AUTHORIZATION},
    redirect, retry, Url,
};
use serde_json::Value;
use std::{
    io::Read,
    time::{Duration, Instant},
};

pub(crate) fn local_memory() -> pm_executor::capacity::MemorySample {
    use std::path::Path;
    pm_executor::capacity::sample_memory(Path::new("/proc"), Path::new("/sys/fs/cgroup"))
}

const MAX_RESPONSE: u64 = 16 * 1024 * 1024;

pub struct Host {
    client: Client,
    base: Url,
    journal: Option<CompletionJournal>,
    authorization: HeaderValue,
}

impl Host {
    pub fn new(url: &str, token: &str, timeout: Duration) -> Result<Self, Error> {
        let base = Url::parse(url).map_err(|_| Error::Configuration)?;
        let loopback = matches!(base.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if !(base.scheme() == "https" || (base.scheme() == "http" && loopback))
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
            || token.is_empty()
            || token.bytes().any(|c| !c.is_ascii_graphic())
            || timeout.is_zero()
        {
            return Err(Error::Configuration);
        }
        let mut authorization =
            HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| Error::Configuration)?;
        authorization.set_sensitive(true);
        let client = Client::builder()
            .gzip(true)
            .timeout(timeout)
            .redirect(redirect::Policy::none())
            .retry(retry::never())
            .build()
            .map_err(|_| Error::Configuration)?;
        Ok(Self {
            client,
            base,
            journal: None,
            authorization,
        })
    }

    /// Enable crash-safe completion fences before claiming work. Reopen the
    /// same trusted, persistent file on every restart, including after upgrades.
    pub fn with_completion_journal(mut self, file: &std::path::Path) -> Result<Self, Error> {
        self.journal = Some(CompletionJournal::open(file)?);
        Ok(self)
    }
    pub fn pending_completions(&self, worker: &str) -> Result<Vec<PendingCompletion>, Error> {
        self.journal
            .as_ref()
            .ok_or(Error::Journal)?
            .pending(self.base.as_str(), worker)
    }
    pub fn completion_state(
        &self,
        worker: &str,
        job: &str,
        epoch: i32,
    ) -> Result<Option<State>, Error> {
        self.journal
            .as_ref()
            .ok_or(Error::Journal)?
            .lookup(self.base.as_str(), worker, job, epoch)
    }

    fn endpoint(&self, segments: &[&str]) -> Result<Url, Error> {
        let mut url = self.base.clone();
        {
            let mut path = url.path_segments_mut().map_err(|_| Error::Configuration)?;
            path.pop_if_empty().extend(["api", "verifiers"]);
            for segment in segments {
                if !crate::valid_path_segment(segment) {
                    return Err(Error::InvalidReply);
                }
                path.push(segment);
            }
        }
        Ok(url)
    }

    fn post(&self, segments: &[&str], body: &Value) -> Result<Value, Error> {
        let response = self
            .client
            .post(self.endpoint(segments)?)
            .header(AUTHORIZATION, self.authorization.clone())
            .json(body)
            .send()
            .map_err(|_| Error::Transport)?;
        if response.status().as_u16() != 200 {
            return Err(Error::Status(response.status().as_u16()));
        }
        Self::read_reply(response)
    }

    fn read_reply(response: reqwest::blocking::Response) -> Result<Value, Error> {
        let mut bytes = Vec::new();
        response
            .take(MAX_RESPONSE + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Error::Transport)?;
        if bytes.len() as u64 > MAX_RESPONSE {
            return Err(Error::InvalidReply);
        }
        serde_json::from_slice(&bytes).map_err(|_| Error::InvalidReply)
    }

    pub fn heartbeat(&self, reg: &mut Registration, mut payload: Value) -> Result<Value, Error> {
        if !payload["capabilities"].is_object() {
            reg.ready = false;
            return Err(Error::InvalidInventory);
        }
        let status = reg.sample_capacity(Instant::now(), local_memory);
        payload["available_memory_bytes"] = status["available_bytes"].clone();
        payload["capabilities"]["memory_pressure"] = status;
        #[cfg(target_os = "linux")]
        if let Some(sample) = reg.hardware.local(Instant::now()) {
            payload["capabilities"]["hardware"] = sample.clone();
        }
        reg.heartbeat(payload, |page| self.post(&["heartbeat"], page))
    }
    pub fn claim_personal(&self, reg: &mut Registration) -> Result<Option<Lease>, Error> {
        if reg.shared_drafts {
            return Err(Error::NotReady);
        }
        let (reply, sent) = self.request_draft(reg)?;
        let mut lease = reg.accept_claim(&reply, sent, Instant::now())?;
        if let Some(lease) = &mut lease {
            self.restore_completion(lease)?;
        }
        Ok(lease)
    }
    fn request_draft(&self, reg: &mut Registration) -> Result<(Value, Instant), Error> {
        reg.sample_capacity(Instant::now(), local_memory);
        let worker = reg.worker.clone();
        let claim_id = if let Some(existing) = reg.pending_claim_id() {
            existing.to_string()
        } else if let Some(journal) = &self.journal {
            match journal.pending_claim(self.base.as_str(), &worker)? {
                Some(existing) => {
                    reg.set_pending_claim_id(Some(existing.clone()));
                    existing
                }
                None => {
                    let fresh = crate::nonce()?;
                    journal.save_pending_claim(self.base.as_str(), &worker, &fresh)?;
                    reg.set_pending_claim_id(Some(fresh.clone()));
                    fresh
                }
            }
        } else {
            let fresh = crate::nonce()?;
            reg.set_pending_claim_id(Some(fresh.clone()));
            fresh
        };
        let body = reg.draft_claim_with_id(&claim_id)?;
        let sent = Instant::now();
        let clear = |reg: &mut Registration| -> Result<(), Error> {
            reg.set_pending_claim_id(None);
            if let Some(journal) = &self.journal {
                journal.clear_pending_claim(self.base.as_str(), &worker)?;
            }
            Ok(())
        };
        match self.post(&["jobs", "claim"], &body) {
            Ok(reply) => {
                clear(reg)?;
                Ok((reply, sent))
            }
            Err(err @ Error::Status(code))
                if (400..=499).contains(&code) && !matches!(code, 408 | 429) =>
            {
                clear(reg)?;
                Err(err)
            }
            Err(err @ Error::InvalidReply) => {
                // HTTP 200 completed with an unusable payload; retire the claim
                // nonce rather than replaying against a permanently malformed reply.
                clear(reg)?;
                Err(err)
            }
            Err(err) => Err(err),
        }
    }
    #[cfg(target_os = "linux")]
    pub(crate) fn claim_draft(
        &self,
        reg: &mut Registration,
    ) -> Result<Option<(Lease, Option<&'static str>)>, Error> {
        let (reply, sent) = self.request_draft(reg)?;
        let mut claim = reg.decode_draft(&reply, sent, Instant::now())?;
        if let Some((lease, _)) = &mut claim {
            self.restore_completion(lease)?;
        }
        Ok(claim)
    }
    pub(crate) fn restore_completion(&self, lease: &mut Lease) -> Result<(), Error> {
        if let Some(journal) = &self.journal {
            let job = lease.job();
            if let Some(state) = journal.lookup(
                self.base.as_str(),
                &job.worker_id,
                &job.job_id,
                job.lease_epoch,
            )? {
                lease.restore_completion(state);
            }
        }
        Ok(())
    }
    pub fn renew(&self, lease: &mut Lease) -> Result<(), Error> {
        self.restore_completion(lease)?;
        let sent = Instant::now();
        let body = lease.heartbeat(sent)?;
        match self.post(&["jobs", &lease.job().job_id, "heartbeat"], &body) {
            Ok(reply) => lease.renewed(200, &reply, sent, Instant::now()),
            Err(Error::Status(code @ (403 | 404 | 409))) => {
                lease.cancel();
                Err(Error::Status(code))
            }
            Err(error) => Err(error),
        }
    }
    /// After an ambiguous delivery the lease remains Unconfirmed. The caller
    /// must reconcile with the Host before deciding on any further action.
    pub fn complete(&self, lease: &mut Lease, result: Value) -> Result<(), Error> {
        let body = lease.begin_completion(Instant::now(), result)?;
        let job = lease.job();
        let journal_ticket = if let Some(journal) = &self.journal {
            match journal.reserve(
                self.base.as_str(),
                &job.worker_id,
                &job.job_id,
                job.lease_epoch,
                &body["result"],
            )? {
                Reservation::New(ticket) => Some((journal, ticket)),
                Reservation::Confirmed => {
                    lease.restore_completion(State::Confirmed);
                    return Ok(());
                }
                Reservation::Unconfirmed => return Err(Error::Unconfirmed),
            }
        } else {
            None
        };
        // SQLite contention may have consumed the remaining lease interval.
        if Instant::now() >= lease.deadline() {
            if let Some((journal, ticket)) = journal_ticket {
                journal.release(ticket)?;
            }
            lease.abort_completion();
            return Err(Error::NotReady);
        }
        let reply = match self.post(&["jobs", &lease.job().job_id, "complete"], &body) {
            Ok(reply) => reply,
            Err(Error::Status(code @ (400 | 403 | 404 | 409))) => {
                if let Some((journal, ticket)) = journal_ticket {
                    journal.release(ticket)?;
                }
                lease.abort_completion();
                return Err(Error::Status(code));
            }
            Err(error) => return Err(error),
        };
        if reply["ok"] != true {
            return Err(Error::InvalidReply);
        }
        if let Some((journal, ticket)) = journal_ticket {
            journal.confirm(ticket)?;
        }
        lease.acknowledge(&reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread,
    };

    #[test]
    fn rejects_insecure_or_credential_bearing_urls() {
        for url in [
            "http://example.invalid",
            "ftp://host.example",
            "http://host.example/api",
            "https://user@example.invalid",
            "https://example.invalid/?token=fixture",
            "https://example.invalid/#private",
        ] {
            assert!(matches!(
                Host::new(url, "fixture", Duration::from_secs(1)),
                Err(Error::Configuration)
            ));
        }
    }

    #[test]
    fn accepts_loopback_http_for_admission_transport() {
        for url in [
            "https://host.example/api",
            "http://127.0.0.1:8765",
            "http://localhost:8765",
        ] {
            assert!(Host::new(url, "fixture", Duration::from_secs(1)).is_ok());
        }
    }

    #[test]
    fn invalid_heartbeat_clears_previous_readiness_before_io() {
        let host = Host::new("https://example.invalid", "fixture", Duration::from_secs(1)).unwrap();
        let mut reg = Registration::new("test".into()).unwrap();
        reg.ready = true;
        assert_eq!(
            host.heartbeat(&mut reg, json!({})),
            Err(Error::InvalidInventory)
        );
        assert_eq!(reg.personal_claim(), Err(Error::NotReady));
    }

    #[test]
    fn disconnected_completion_is_not_sent_again() {
        use crate::lease::State;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = Host::new(
            &format!("http://{}", listener.local_addr().unwrap()),
            "fixture",
            Duration::from_secs(3),
        )
        .unwrap();
        let server = thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let mut request = BufReader::new(conn);
            let mut line = String::new();
            request.read_line(&mut line).unwrap();
            assert!(line.starts_with("POST /api/verifiers/jobs/sample/complete "));
            let mut length = None;
            loop {
                line.clear();
                assert!(request.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
            }
            let mut body = vec![0; length.unwrap()];
            request.read_exact(&mut body).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap()["lease_epoch"],
                3
            );
            // Drop only after consuming the request, without sending a receipt.
        });
        let mut reg = Registration::new("fixture".into()).unwrap();
        reg.ready = true;
        let job = pm_domain::ClaimedVerificationJob {
            job_id: "sample".into(),
            worker_id: "fixture".into(),
            kind: "L1".into(),
            job_class: "SHORT".into(),
            backend: "lean".into(),
            trust_tier: "DRAFT".into(),
            lease_epoch: 3,
            lease_expires_at: 500.0,
            ..Default::default()
        };
        let mut raw = json!({"job":job});
        raw["job"]["lease_ttl"] = json!(30);
        let now = Instant::now();
        let mut lease = reg.accept_claim(&raw, now, now).unwrap().unwrap();
        let failure = json!({"ok":false,"guard_ok":true,"backend":"lean","compiler_checked":true});
        assert!(host.complete(&mut lease, failure.clone()).is_err());
        server.join().unwrap();
        assert_eq!(lease.state(Instant::now()), State::Unconfirmed);
        assert_eq!(host.complete(&mut lease, failure), Err(Error::NotReady));
    }

    #[test]
    fn never_follow_or_replay_mutating_requests() {
        for status in [307, 503] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}/prefix", listener.local_addr().unwrap());
            let host = Host::new(&base, "fixture", Duration::from_secs(2)).unwrap();
            let server = thread::spawn(move || {
                let (mut conn, _) = listener.accept().unwrap();
                let mut request = BufReader::new(&mut conn);
                let mut line = String::new();
                request.read_line(&mut line).unwrap();
                assert!(line.starts_with("POST /prefix/api/verifiers/heartbeat "));
                let mut auth = false;
                loop {
                    line.clear();
                    assert!(request.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    auth |= line
                        .trim()
                        .eq_ignore_ascii_case("authorization: Bearer fixture");
                }
                assert!(auth);
                let mut body = [0; 2];
                request.read_exact(&mut body).unwrap();
                write!(conn,"HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\nLocation: /second\r\n\r\n").unwrap();
            });
            assert_eq!(
                host.post(&["heartbeat"], &json!({})),
                Err(Error::Status(status))
            );
            server.join().unwrap();
        }
    }

    #[test]
    fn post_advertises_gzip_and_claim_reuses_pending_claim_id_across_transient_errors() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("journal.sqlite");
        let host = Host::new(&format!("http://{addr}"), "fixture", Duration::from_secs(5))
            .unwrap()
            .with_completion_journal(&journal)
            .unwrap();
        let mut reg = Registration::new("w1".into()).unwrap();
        reg.ready = true;

        let server = std::thread::spawn(move || {
            let mut seen_ids = Vec::new();
            for (idx, status) in [429_u16, 503, 200, 403, 200].into_iter().enumerate() {
                let (mut conn, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut len = 0usize;
                let mut has_gzip = false;
                loop {
                    line.clear();
                    reader.read_line(&mut line).unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if lower.starts_with("accept-encoding:") && lower.contains("gzip") {
                        has_gzip = true;
                    }
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                assert!(has_gzip, "request {idx} missing Accept-Encoding: gzip");
                let mut buf = vec![0u8; len];
                reader.read_exact(&mut buf).unwrap();
                let body: Value = serde_json::from_slice(&buf).unwrap();
                seen_ids.push(body["claim_id"].as_str().unwrap().to_string());
                let reply = if status == 200 { "{}" } else { "" };
                write!(
                    conn,
                    "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
            }
            seen_ids
        });

        assert_eq!(
            host.request_draft(&mut reg).unwrap_err(),
            Error::Status(429)
        );
        // Even a fresh Registration recovers the persisted claim_id from SQLite.
        let mut reg2 = Registration::new("w1".into()).unwrap();
        reg2.ready = true;
        assert_eq!(
            host.request_draft(&mut reg2).unwrap_err(),
            Error::Status(503)
        );
        assert!(host.request_draft(&mut reg2).is_ok());
        // Deterministic 403 clears the claim_id so the next call generates a fresh one.
        assert_eq!(
            host.request_draft(&mut reg2).unwrap_err(),
            Error::Status(403)
        );
        assert!(host.request_draft(&mut reg2).is_ok());

        let ids = server.join().unwrap();
        assert_eq!(ids[0], ids[1]);
        assert_eq!(ids[1], ids[2]);
        assert_ne!(ids[2], ids[3]);
        assert_ne!(ids[3], ids[4]);
    }
}

#[cfg(test)]
mod recovery_tests;
