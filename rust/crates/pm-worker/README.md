# Rust Worker protocol library

The library currently implements a single personal L1 draft lane. Use `transport::Host` on a dedicated blocking thread with an HTTPS base URL, a device credential and a nonzero timeout. Only loopback addresses may use HTTP. The client keeps the base path, rejects URL credentials, does not follow redirects and never automatically retries a POST.

`Registration::heartbeat` sends protocol 1 inventory pages, stopping at the first missing acknowledgement or retired response. After the caller supplies a real self-check result, the final heartbeat must report a healthy instance and L1 support. Keep the same registration for the lifetime of the process. Do not reuse it across Hosts.

A lease belongs to one job and epoch. Call `renew` before its deadline. Stop execution on lease loss. A transport error during completion leaves the lease `Unconfirmed`. Reconcile against the authoritative Host before taking further action. In-memory state does not survive restart. This client does not implement shared admission, untrusted code execution, certificate queues, a daemon, or installation artifacts.

Run `cargo test --locked --manifest-path rust/Cargo.toml -p pm-worker` for protocol tests. With `PROOFMESH_REQUIRE_PG_TEST=1` and `PROOFMESH_DATABASE_URL` set to a disposable PostgreSQL 16 database, run `cargo test --locked --manifest-path rust/Cargo.toml -p pm-host rust_worker_http_roundtrip` for an isolated loopback Host and database. The fixture supplies a synthetic self-check and a negative result, checks both job rows directly and on Linux verifies that the Host persisted the locally sampled hardware.

The HTTP client samples host and cgroup headroom before each heartbeat and personal claim, at most once per second per registration. Below 3 GiB it stops new claims while allowing existing leases to renew and report results. Recovery needs three consecutive samples at or above 3.5 GiB and a fresh healthy heartbeat. Missing readings do not recover a paused Worker. A v1 memory controller wins on hybrid hosts. On v2 only inactive file pages count as reclaimable, bounded by current usage. The smallest applicable parent or host headroom wins.

On Linux, `Host::heartbeat` attaches `capabilities.hardware` before splitting inventory pages. Each registration caches the last valid sample for 60 seconds using a monotonic clock. `collected_at` uses Unix seconds. The Host allowlist also runs before transmission. The inventory includes CPU topology, kernel, host memory, root filesystem usage, and cgroup v2 limits and throttling. On cgroup v1 the container measurements are unknown. Missing procfs readings can yield zero total or unknown available memory. Hardware inventory never determines claim eligibility. Other platforms retain the caller's payload.

The Python Worker still ships. Keep `tests/test_hardware.py` while comparing the following cases on Linux with `cargo test --locked --manifest-path rust/Cargo.toml -p pm-worker hardware`.

| Python case | Rust case | Expected result |
| --- | --- | --- |
| `test_cpu_fields_counts_physical_cores_across_all_cpuinfo_blocks` | `physical_cores_are_socket_core_pairs` | Four distinct socket/core pairs. Use the first model and 2400 MHz reading. A repeated pair adds no physical core. |
| `test_hardware_cache_is_first_sample_then_at_sixty_seconds` | `refresh_at_sixty_seconds_and_keep_last_good_sample` | Samples at 0 and 60 seconds, reuse at 10 and 59.999 seconds. A failed refresh preserves the last sample. |
| `test_sample_uses_mounted_cgroup_and_portable_disk_usage` | `mounted_cgroup_v2_and_portable_disk_usage` | Missing child and parent traversal both use the mounted root. Ignore malformed counter lines. Read total and available bytes from the fixture filesystem. |

The Host stores hardware and its collection time together. For a continuing Worker ID an older or equal timestamp cannot replace the stored sample. The rest of the heartbeat still updates. An accepted self-check instance change with a valid sample starts a new clock baseline. Absent or malformed hardware preserves the previous pair. A retired instance cannot update it.

For the Linux container check, build the `pm-worker` library test executable using `cargo test --locked --manifest-path rust/Cargo.toml -p pm-worker --lib --no-run --message-format=json` and copy the reported executable into a compatible test image as `worker-test`. With a cgroup v2 limit of 512 MiB (`mem_limit: 512m`), run `worker-test --ignored --exact hardware::tests::reports_container_limit_separately_from_host_memory`. It verifies the host total against procfs and the container limit against 536870912 bytes. The default suite uses synthetic mount fixtures.

`Host::supervise` runs a trusted local operation under an accepted lease. Pass the supplied cancellation flag through to `pm_executor::run`, `run_cache_build` or `run_trusted_probe`. The supervisor renews at one third of the initial remaining duration. An independent watchdog signals cancellation at the monotonic deadline or on local shutdown, including while the renewal call is blocked. A conflict or lost lease discards the result and prevents completion. Temporary transport errors leave the deadline unchanged. The caller waits for in-flight HTTP and the cooperative operation to return. This API neither submits a result nor admits arbitrary job source for execution.
