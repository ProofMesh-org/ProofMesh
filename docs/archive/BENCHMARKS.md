> **归档文档（历史留痕，不再维护）**：适用版本/基线 `#47 / 6b1f5606`；现役替代入口见 [做实验与自定义研究台](../EXPERIMENT_AND_CUSTOMIZATION.md)。

# Local Lean benchmarks

```sh
proofmesh benchmark list
proofmesh benchmark check LONG-B
proofmesh benchmark check LONG-B --assets /private/LONG-B
proofmesh benchmark export LONG-B /new/agent-task
proofmesh benchmark export LONG-B /new/original-task \
  --input-profile original_input --assets /private/LONG-B
proofmesh benchmark environment LONG-B --project /lake/project --lean-bin /toolchain/bin
proofmesh benchmark run LONG-B candidate.lean --sha256 <candidate-sha256> \
  --project /lake/project --lean-bin /toolchain/bin --run-dir /private/experiment
proofmesh benchmark reference LONG-B --assets /private/LONG-B \
  --project /lake/project --lean-bin /toolchain/bin --run-dir /private/reference-run
proofmesh benchmark run-status LONG-B --run-dir /private/experiment
proofmesh benchmark import-history external-history.json --evidence-dir /private/evidence \
  --output /private/archived-history.json
proofmesh benchmark compare /private/archived-history.json /private/reference-run/LONG-B/1/result.json \
  --baseline-index 0
```

Use the physical toolchain's bin directory for `--lean-bin` and a trusted Lake project with the pinned dependency checkout and compiled cache. Candidate execution defaults to ProofMesh's bwrap L1 backend. Use `--trusted-host` only for a trusted submission on a private local machine or a privately isolated host. The project and its cache are part of the trusted verifier environment.

Keep one evaluator-owned run directory per experiment. Its first use binds the manifest, budget, input hashes, workflow, experiment configuration and verifier policy. Each atomic reservation increments the submission sequence. Guard rejection consumes its slot and records zero compiler invocations. Environment preflight failures leave the slot count intact. A reservation without a terminal receipt appears as `PENDING_OR_INTERRUPTED` with an unknown compiler invocation count. A launched Lake process is recorded separately as `launcher_invoked`. `compiler_invoked` and `verification_attempts` remain null when no Lean execution evidence is observed; such a slot is not a confirmed Lean invocation. The receipt includes both source hashes, the executed argument vector and effective resource settings when available. `run-status` reads the current totals independently of the snapshot saved in a receipt.

The evaluator controls the registry, trusted Lean contract, run directory and history. Give the evaluated agent only the exported directory. The default `public_regression` profile exports the task restatement. `original_input` exports the same task statement together with the hashed original paper and mathematical audit from the evaluator's authorized asset directory. Both profiles publish a file allowlist with hashes, and runs record the selected profile and observed hashes. The historical experiments used original materials and campaign-specific context, distinct from the public regression restatement. Obtain original materials and reference files through the evaluation owner. LONG-B becomes a public regression sample once released. Blind evaluation requires separately held tasks and answers.

LONG-B checks the finite sum, scalar bounds and operator inequality through frozen Lean declarations. The candidate body must balance all namespace and section commands inside an evaluator-owned section. Comments may precede or separate import commands; forbidden-token restrictions still apply to comments. Local instances are permitted inside the candidate section, but global instances, exports and reserved scope names are rejected. After that section closes, the contract consumes absolute root names and Lean audits both the roots and the named contract certificates. The pinned reference retains its original bytes and embedded audits as the compiled source prefix, followed by the current contract and its certificate audits. The receipt identifies the current contract hash and the complete compiled source hash. Older local receipts lacking current contract evidence cannot establish a current strict pass; historical external evidence remains historical. The runner reports `ROOT_MISSING`, `CONTRACT_MISMATCH` or `SEMANTIC_REVIEW_REQUIRED` separately. A contract mismatch may also warrant review of an alternative encoding.

Receipts retain observed axioms and report issues even when Lean exits unsuccessfully. These observations describe individual declarations. Certification of the complete task requires a successful strict run. A local receipt describes one submission, so its confirmed Lean invocation count is at most one; historical external records may report cumulative attempts. Precompiler states (`GUARD_REJECTED`, `NOT_RUN`, `ENV_BLOCKED`) have no launcher exit or axiom evidence. An unknown compiler invocation can retain missing-audit observations but not affirmative execution or axiom reports. The audit issue map, when provided, must agree with the observed axiom sets. Precise root/contract failure classifications require complete diagnostics. With `--evidence-dir`, these classifications also require the generated source path, the current contract fingerprint and a compiled-source hash matching the module reconstructed from the candidate and trusted contract. Legacy external records without this provenance may use the coarse `COMPILE_FAILED` status, but cannot establish a precise classification. Run binding compares canonical JSON, distinguishing booleans from numbers in configuration. Legacy historical receipts may omit the explicit launcher, compiler, or audit-issue fields where the remaining evidence is consistent.

## Adding a task or evaluation configuration

Add a directory containing `benchmark.json` with schema version 1 and SHA-256 fingerprints for the task text and the trusted Lean checks. Supply theorem names for both candidate and reference audits. Place additional tasks in a separate registry using `proofmesh benchmark --registry /private/tasks list`. Call the same runner for each chosen task/configuration when building a batch. Keep each experiment's directory and configuration alongside its results.

Pass an experiment JSON object through `--config`. The example records a model adapter, the Skill and prompt revision, a static dependency graph and sourced costs. The runner stores metadata and checks the dependency graph. An external model adapter can generate a candidate file and hand its SHA-256 to the CLI. No model provider is required.

```json
{
  "adapter": {"name": "local-client", "version": "1"},
  "model": {"id": "example", "reasoning_effort": null, "source": "operator"},
  "skill": {"id": null, "revision": null},
  "prompt": {"revision": "1"},
  "decomposition": {
    "strategy": "static",
    "nodes": [
      {"id": "scalar", "model_tier": "low", "verifications": 1},
      {"id": "operator", "depends_on": ["scalar"], "model_tier": "high"}
    ],
    "reclaims": 0,
    "replans": 0
  },
  "costs": {
    "model_tokens": {"value": null, "source": null},
    "planner_tokens": {"value": null, "source": null},
    "verifier_cpu_seconds": {"value": null, "source": null},
    "user_quota": {"value": null, "source": null}
  }
}
```

Historical JSON can contain external verifier records or self-reported entries. External records declare their origin and include candidate and log SHA-256 values, the verification budget and observed results. `--evidence-dir` validates actual files named by the record's `evidence_files.candidate` and `evidence_files.log`, recalculating metrics, named axiom observations and audit outcomes. A zero-call receipt cannot be backed by a Lean startup marker or source-position diagnostic. A complete passing audit cannot be imported as `AUDIT_FAILED`. Grades are `asserted`, `internally_consistent` and `files_checked`. Import and comparison never attest mathematical success from producer-supplied metadata or matching file hashes. The live Runner sets certification only for an executed strict pass. For local strict-pass receipts with evidence files, the generated source is reconstructed and its fingerprint must match; this checks provenance consistency, not the truth of a claimed external execution. Timeout and termination exit codes cannot be recorded as ordinary or fine-grained compile failures.

`candidate_lines` counts LF-delimited physical lines, including blanks and comments, with no extra line for a final newline. `candidate_effective_lines` counts nonblank lines after masking Lean comments. `--baseline-index` selects a zero-based index across the supplied record files. Numeric deltas apply to records of the same task. Review model, Skill, heartbeat, input, host and isolation before interpreting them.
