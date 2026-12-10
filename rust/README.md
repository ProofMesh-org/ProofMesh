# ProofMesh Rust Host Control Plane (`rust/`)

Incremental Rust rewrite of the ProofMesh Host control plane (tracking issue `#312`, Phase 0 `#313`).
Built to talk directly to the existing PostgreSQL 16 schema and adopt routes from `proofmesh/server.py`
and `proofmesh/service.py` using the Strangler Fig pattern without disturbing ongoing Python tracks.

## Physical 3-Layer Architecture

```text
pm-host  (composition root: config, pool wiring, DI, graceful shutdown)
  ├── pm-router   (Axum HTTP/MCP routes, extractors, middleware, HTTP error mapping)
  │      │        FORBIDDEN: pm-data, sqlx, tokio-postgres
  │      ▼
  ├── pm-service  (domain orchestration, auth guards, state machines)
  │      │        FORBIDDEN: pm-router, axum, tower, http, sqlx
  │      ▼
  ├── pm-data     (PostgreSQL 16 repositories, SKIP LOCKED queues, MockRepo)
  │      │        FORBIDDEN: pm-service, pm-router, axum, tower, http
  │      ▼
  └── pm-domain   (shared DTOs, domain models, DomainError — zero I/O)
```

## Verification Commands

```bash
python3 scripts/check_rust_layers.py
python3 scripts/check_rust_layers.py --self-test
cargo fmt --manifest-path rust/Cargo.toml --all -- --check
cargo clippy --manifest-path rust/Cargo.toml --workspace --all-targets -- -D warnings
cargo test --manifest-path rust/Cargo.toml --workspace
```

## Running the Phase 0 Skeleton

```bash
PROOFMESH_RUST_BIND=127.0.0.1:8787 cargo run --manifest-path rust/Cargo.toml -p pm-host
```

In Phase 0 (`#313`), `GET /api/health` returns `200 OK` with `"db_wired": false`, while
`GET /api/runtime` returns `503 Service Unavailable` until `#314` (`pm-data` PostgreSQL 16)
and `#315` (`pm-service`) wire live state.
