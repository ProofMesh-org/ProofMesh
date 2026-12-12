# Rust Worker protocol library

The library currently implements a single personal L1 draft lane. Use `transport::Host` on a dedicated blocking thread with an HTTPS base URL, a device credential and a nonzero timeout. Only loopback addresses may use HTTP. The client keeps the base path, rejects URL credentials, does not follow redirects and never automatically retries a POST.

`Registration::heartbeat` sends protocol 1 inventory pages, stopping at the first missing acknowledgement or retired response. After the caller supplies a real self-check result, the final heartbeat must report a healthy instance and L1 support. Keep the same registration for the lifetime of the process. Do not reuse it across Hosts.

A lease belongs to one job and epoch. Call `renew` before its deadline. Stop execution on lease loss. A transport error during completion leaves the lease `Unconfirmed`. Reconcile against the authoritative Host before taking further action. In-memory state does not survive restart. This client does not implement shared admission, untrusted code execution, certificate queues, a daemon, or installation artifacts.

Run `cargo test --locked --manifest-path rust/Cargo.toml -p pm-worker` for protocol tests. With `PROOFMESH_REQUIRE_PG_TEST=1` and `PROOFMESH_DATABASE_URL` set to a disposable PostgreSQL 16 database, run `cargo test --locked --manifest-path rust/Cargo.toml -p pm-host rust_worker_http_roundtrip` for an isolated loopback Host and database. The fixture supplies synthetic measurements and a negative result, then checks both job rows directly.
