#!/usr/bin/env python3
"""Synthetic Lean DAG with one module per node and actual hash-cache call counts."""
from __future__ import annotations
import hashlib, json, os, subprocess, tempfile, time
from pathlib import Path

ROOT = Path(__file__).resolve().parent
LEAN = os.environ.get("LEAN", "lean")
DEPTH, WIDTH = 5, 3

def sha(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()

def emit(base: Path):
    g = base / "G"; g.mkdir()
    (g / "Core.lean").write_text("namespace G\ndef Claim (n : Nat) : Prop := n = n\nend G\n", encoding="utf-8")
    layers = [["N0"]]
    (g / "N0.lean").write_text("import G.Core\nnamespace G.N0\ntheorem proof : ∀ n, G.Claim n := by intro n; rfl\nend G.N0\n", encoding="utf-8")
    for layer in range(1, DEPTH + 1):
        prev, cur = layers[-1], []
        for col in range(WIDTH):
            mod = f"L{layer}_{col}"
            imports = "\n".join(f"import G.{x}" for x in prev)
            binders = " ".join(f"(h{i} : ∀ n, G.Claim n)" for i in range(len(prev)))
            (g / f"{mod}.lean").write_text(
                f"import G.Core\n{imports}\nnamespace G.{mod}\ntheorem proof {binders} : ∀ n, G.Claim n := h0\nend G.{mod}\n", encoding="utf-8")
            cur.append(mod)
        layers.append(cur)
    imports = "\n".join(f"import G.{x}" for layer in layers for x in layer)
    wrappers = []
    for layer_ix in range(1, len(layers)):
        prev, cur = layers[layer_ix - 1], layers[layer_ix]
        args = " ".join((f"G.{x}.proof" if layer_ix == 1 else f"closed_{x}") for x in prev)
        for x in cur:
            wrappers.append(f"theorem closed_{x} : ∀ n, Claim n := {x}.proof {args}")
    wrappers.append(f"theorem closed_target : ∀ n, Claim n := closed_{layers[-1][0]}")
    (g / "Wrapper.lean").write_text(f"import G.Core\n{imports}\nnamespace G\n" + "\n".join(wrappers) + "\nend G\n", encoding="utf-8")
    (base / "Consumer.lean").write_text("import G.Wrapper\ntheorem downstream : ∀ n, G.Claim n := by exact G.closed_target\n", encoding="utf-8")
    (base / "WrongOrder.lean").write_text("import G.Core\nnamespace G.Bad\ntheorem too_early : ∀ n, G.Claim n := later\ntheorem later : ∀ n, G.Claim n := by intro n; rfl\nend G.Bad\n", encoding="utf-8")
    return layers

def main():
    calls = 0
    def compile_one(base, rel, env):
        nonlocal calls
        calls += 1
        start = time.perf_counter()
        p = subprocess.run([LEAN, "-o", f"{rel}.olean", f"{rel}.lean"], cwd=base, env=env, text=True, encoding="utf-8", errors="replace", capture_output=True)
        if p.returncode: raise RuntimeError(f"{rel}: {p.stdout}{p.stderr}")
        return time.perf_counter() - start
    with tempfile.TemporaryDirectory(prefix="closure-proto-") as tmp:
        base = Path(tmp); layers = emit(base)
        env = os.environ.copy(); env["LEAN_PATH"] = str(base)
        ordered = ["G/Core", "G/N0"] + [f"G/{x}" for layer in layers[1:] for x in layer] + ["G/Wrapper"]
        manifest = {}; cold_secs = 0.0
        for rel in ordered:
            manifest[rel] = sha((base / f"{rel}.lean").read_bytes())
            cold_secs += compile_one(base, rel, env)
        cold_calls = calls
        core_hash = sha((base / "G/Core.olean").read_bytes())
        hot_hits = 0
        for rel in ordered:
            src_hash = sha((base / f"{rel}.lean").read_bytes())
            if manifest.get(rel) == src_hash and (base / f"{rel}.olean").is_file(): hot_hits += 1
            else: compile_one(base, rel, env)
        hot_dep_calls = calls - cold_calls
        before_consumer = calls
        downstream_secs = compile_one(base, "Consumer", env)
        downstream_calls = calls - before_consumer
        start = time.perf_counter()
        p = subprocess.run([LEAN, "WrongOrder.lean"], cwd=base, env=env, text=True, encoding="utf-8", errors="replace", capture_output=True)
        wrong_secs = time.perf_counter() - start
        if p.returncode == 0: raise RuntimeError("wrong-order fixture unexpectedly compiled")
        diagnostic = (p.stdout + p.stderr).strip()
        if "Unknown identifier `later`" not in diagnostic or "WrongOrder.lean:" not in diagnostic:
            raise RuntimeError(f"unexpected wrong-order failure: {diagnostic}")
        report = {
            "lean": subprocess.run([LEAN, "--version"], capture_output=True, text=True, encoding="utf-8", errors="replace").stdout.strip(),
            "depth": DEPTH, "width": WIDTH, "node_count": sum(map(len, layers)), "module_count_including_core": len(ordered),
            "core_olean_sha256": core_hash, "cold_dependency_compile_calls": cold_calls,
            "cold_dependency_compile_seconds": round(cold_secs, 6), "hot_hash_cache_hits": hot_hits,
            "hot_dependency_compile_calls": hot_dep_calls, "downstream_compile_calls": downstream_calls,
            "downstream_compile_seconds": round(downstream_secs, 6), "wrong_order_exit_code": p.returncode,
            "wrong_order_seconds": round(wrong_secs, 6), "wrong_order_diagnostic": diagnostic,
        }
    report["temporary_build_cleaned"] = not Path(tmp).exists()
    (ROOT / "report.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(report, indent=2))

if __name__ == "__main__": main()
