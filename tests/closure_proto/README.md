# Lean closure prototype

Run `python per_node.py` from any directory with Python 3 and Lean on `PATH` (or set `LEAN`). The script creates a deterministic synthetic DAG and compiles each node into its own namespaced `.olean` under a temporary directory.

The fixture has a base node and five layers of three nodes. Each node takes the previous layer's closed theorem statements as explicit universally quantified parameters. A generated `G.Wrapper` applies these declarations in frozen topological order and exports `G.closed_target`; `Consumer.lean` imports that module and proves its theorem with `exact G.closed_target`.

The cold count is the number of actual Lean compiler subprocess calls for Core, all nodes, and Wrapper. The hot pass hashes each source against the manifest created during the cold pass and verifies the corresponding `.olean` exists; only a miss invokes Lean. The report records those actual calls, cache hits, elapsed times, and the expected unknown-identifier error from the deliberately out-of-order fixture. The entire build directory is a `TemporaryDirectory` and is removed before the report is written.

All propositions and proofs are synthetic (`n = n`). This experiment checks generated Lean typing, module boundaries, ordering, and cache mechanics only; it says nothing about mathematical proof validity in a real task.
