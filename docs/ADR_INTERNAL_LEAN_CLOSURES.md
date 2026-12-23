# Internal Lean closures (proposed, opt-in)

Baseline: Host dev 93365c5, Verifier dev 291a615. Host pins e0ed9df.
[Routing #16](https://github.com/ProofMesh-org/ProofMesh/issues/16) separates actual imports
and affinity. [#637](https://github.com/ProofMesh-org/ProofMesh/pull/637) supplied a
private Linux cache for independently authorized inputs. [Verifier #11](https://github.com/ProofMesh-org/ProofMesh-Verifier/pull/11)
was closed unmerged. Do not copy its server or relax executor authentication.

Host pm-service/verifier/assembly.rs checks leaves/glue under local hypotheses.
pm-data/repo/merge.rs reads terminal nodes in one snapshot. assembly/merge.rs
replays previous results through let bindings. reconciler/merge.rs enqueues
the entire source and client.rs checks the signed request. Verifier server
payload.rs hashes source, queue.rs fences leases, pm-worker/service/plan.rs
calls verify. pm-executor/overlay.rs and verify_with_overlays are separate APIs.

## Decision

* A conditional theorem proves D1 → … → Dn → T. Only a kernel-checked
  application to closed proofs of the ordered, frozen premises exports T.
  Preserve quantifiers including implicit parameters with explicit @ applications.
  Importing a Lean module also exposes its ancestors. Authorize the entire
  reachable graph. Reject missing, cyclic, duplicated or stale identities.
* Host selects task-local verified bodies and glue from a frozen snapshot,
  validates imports, constructs deterministic modules and a tiny consumer,
  and owns eligibility. A local object is never authority. Start with terminal
  graphs, using the existing merge boundary. Do not import draft output.
  A closed export is internal. It does not grant contribution, FULL, L2,
  gateway release or certification. Keep standalone whole-source preflight.
* Use a distinct lean4:closure-v1 capability. Carry a bounded JSON document
  as the exact UTF-8 source bytes in the existing data-only payload.
  Sign the existing request including SHA-256 of those bytes. Bind policy,
  baseline (toolchain, manifest, project revision), ordered edges, sources,
  target signature, allowed imports and snapshot evidence. Match all redundant
  fields. No paths, binary downloads or caller-selected executables.
  Old workers cannot claim this lane. Disable scheduling before rollback.
* Worker checks local baseline and strict guards before compilation. Build
  once per immutable version in a private cache. Include transitive paths
  when compiling grandchildren. Check artifacts on every use and fail closed
  on corruption. Audit the consumer against its frozen type and transitive
  axioms. Retain the global lock until staging recovery and contention
  measurements justify narrower locking. Local process isolation remains required.
* On completion verify HMAC, trusted identity, lease, epoch, request bindings
  and result. Re-read eligibility under transaction before publication.
  Revocation invalidates descendants regardless of cache presence. Requeue
  infrastructure faults separately from rejected proofs. A closure-only
  failure must never issue a proof rejection or award credit.

## Acceptance and rollback

Run a real parameterized diamond, transitive-only reference, malformed edge,
changed leaf, reused cache with zero dependency compiles, concurrent callers,
tampered object, stale receipt, legacy routing and draft isolation. Compare
cold and warm wall time and lock contention separately. Roll out executor
before enabling Host. Disable Host first and drain the dedicated lane to
roll back. Keep existing lanes and final review independently usable.
No production rollout or cross-machine binary distribution in this change.
