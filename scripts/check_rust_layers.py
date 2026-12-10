#!/usr/bin/env python3
"""Enforce physical 3-layer crate & import boundaries for ProofMesh Rust Host (#313).

Rules:
- pm-domain : zero I/O / framework deps and zero internal crate deps
- pm-data   : may depend on pm-domain; forbids pm-service, pm-router, pm-host, axum, tower, http
- pm-service: may depend on pm-domain & pm-data; forbids pm-router, pm-host, axum, tower, http, sqlx, tokio-postgres, deadpool-postgres
- pm-router : may depend on pm-domain & pm-service; forbids pm-data, pm-host, reqwest, sqlx, tokio-postgres, deadpool-postgres
- pm-host   : composition root (only crate allowed to assemble all three layers)
"""

from __future__ import annotations

import argparse
import re
import sys
import tempfile
from pathlib import Path

try:
    import tomllib  # Python 3.11+
except ModuleNotFoundError:  # pragma: no cover - Python 3.10 fallback
    tomllib = None

FORBIDDEN_DEPS: dict[str, set[str]] = {
    "pm-domain": {
        "pm-data",
        "pm-service",
        "pm-router",
        "pm-host",
        "axum",
        "tower",
        "http",
        "sqlx",
        "tokio-postgres",
        "deadpool-postgres",
        "reqwest",
    },
    "pm-data": {
        "pm-service",
        "pm-router",
        "pm-host",
        "axum",
        "tower",
        "http",
    },
    "pm-service": {
        "pm-router",
        "pm-host",
        "axum",
        "tower",
        "http",
        "sqlx",
        "tokio-postgres",
        "deadpool-postgres",
    },
    "pm-router": {
        "pm-data",
        "pm-host",
        "reqwest",
        "sqlx",
        "tokio-postgres",
        "deadpool-postgres",
    },
    # pm-bench is a standalone black-box load/parity tool crate (#317): it only
    # speaks HTTP to a running Host; internal layers and DB drivers are off-limits.
    "pm-bench": {
        "pm-domain",
        "pm-data",
        "pm-service",
        "pm-router",
        "pm-host",
        "axum",
        "tower",
        "sqlx",
        "tokio-postgres",
        "deadpool-postgres",
    },
}

REQUIRED_CRATES = ("pm-domain", "pm-data", "pm-service", "pm-router", "pm-host")


def _parse_cargo_deps_fallback(text: str) -> set[str]:
    deps: set[str] = set()
    in_dep_section = False
    for raw in text.splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]"):
            sec = line[1:-1].strip()
            in_dep_section = sec in ("dependencies", "build-dependencies") or sec.endswith(".dependencies")
            continue
        if in_dep_section and "=" in line:
            key = line.split("=", 1)[0].strip().strip('"').strip("'")
            if key:
                deps.add(key.split(".", 1)[0])
    return deps


def _extract_prod_deps(cargo_toml: Path) -> set[str]:
    text = cargo_toml.read_text(encoding="utf-8")
    if tomllib is None:
        return _parse_cargo_deps_fallback(text)
    data = tomllib.loads(text)
    deps: set[str] = set()
    for section in ("dependencies", "build-dependencies"):
        for name, spec in (data.get(section) or {}).items():
            deps.add(name)
            if isinstance(spec, dict) and "package" in spec:
                deps.add(str(spec["package"]))
    for target_cfg in (data.get("target") or {}).values():
        if isinstance(target_cfg, dict):
            for section in ("dependencies", "build-dependencies"):
                for name, spec in (target_cfg.get(section) or {}).items():
                    deps.add(name)
                    if isinstance(spec, dict) and "package" in spec:
                        deps.add(str(spec["package"]))
    return deps


def _strip_comments(source: str) -> str:
    # Strip block comments then line comments so doc examples do not trigger false positives.
    without_block = re.sub(r"/\*.*?\*/", "", source, flags=re.DOTALL)
    lines = []
    for line in without_block.splitlines():
        lines.append(line.split("//", 1)[0])
    return "\n".join(lines)


def _source_without_cfg_test(source: str) -> str:
    # Stop scanning at `#[cfg(test)]` module trailer to keep production code rules focused.
    idx = source.find("#[cfg(test)]")
    return source if idx == -1 else source[:idx]


def check_workspace(rust_root: Path) -> list[str]:
    errors: list[str] = []
    crates_dir = rust_root / "crates"
    if not (rust_root / "Cargo.toml").is_file():
        return [f"missing workspace Cargo.toml at {rust_root / 'Cargo.toml'}"]

    for crate in REQUIRED_CRATES:
        if not (crates_dir / crate / "Cargo.toml").is_file():
            errors.append(f"missing required crate: {crate}")

    for crate, forbidden in FORBIDDEN_DEPS.items():
        cargo_toml = crates_dir / crate / "Cargo.toml"
        if not cargo_toml.is_file():
            continue
        deps = _extract_prod_deps(cargo_toml)
        bad_deps = sorted(deps & forbidden)
        for dep in bad_deps:
            errors.append(f"{crate}/Cargo.toml forbids dependency '{dep}'")

        src_dir = crates_dir / crate / "src"
        if not src_dir.is_dir():
            continue
        forbidden_idents = {name.replace("-", "_") for name in forbidden}
        for rs_file in sorted(src_dir.rglob("*.rs")):
            prod_src = _strip_comments(_source_without_cfg_test(rs_file.read_text(encoding="utf-8")))
            for ident in sorted(forbidden_idents):
                pattern = rf"(?:^|[^A-Za-z0-9_])(?:use\s+{re.escape(ident)}\b|{re.escape(ident)}::)"
                if re.search(pattern, prod_src):
                    rel = rs_file.relative_to(rust_root)
                    errors.append(f"{rel} references forbidden crate '{ident}'")

    return errors


def _make_minimal_workspace(root: Path) -> None:
    root.mkdir(parents=True, exist_ok=True)
    (root / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/*"]\n', encoding="utf-8")
    for crate in REQUIRED_CRATES:
        src = root / "crates" / crate / "src"
        src.mkdir(parents=True, exist_ok=True)
        (root / "crates" / crate / "Cargo.toml").write_text(
            f'[package]\nname = "{crate}"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\n',
            encoding="utf-8",
        )
        (src / "lib.rs" if crate != "pm-host" else src / "main.rs").write_text("", encoding="utf-8")


def run_self_test() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)

        # Positive control: clean workspace passes
        clean = base / "clean"
        _make_minimal_workspace(clean)
        errs = check_workspace(clean)
        assert errs == [], f"clean workspace unexpectedly failed: {errs}"

        # Negative cases: Cargo.toml violations
        cases = [
            ("pm-router", 'pm-data = { path = "../pm-data" }', "pm-router/Cargo.toml forbids dependency 'pm-data'"),
            ("pm-router", 'reqwest = "0.12"', "pm-router/Cargo.toml forbids dependency 'reqwest'"),
            ("pm-service", 'axum = "0.8"', "pm-service/Cargo.toml forbids dependency 'axum'"),
            ("pm-service", 'sqlx = "0.8"', "pm-service/Cargo.toml forbids dependency 'sqlx'"),
            ("pm-data", 'axum = "0.8"', "pm-data/Cargo.toml forbids dependency 'axum'"),
            ("pm-domain", 'reqwest = "0.12"', "pm-domain/Cargo.toml forbids dependency 'reqwest'"),
        ]
        for idx, (crate, dep_line, expected) in enumerate(cases):
            ws = base / f"neg_dep_{idx}"
            _make_minimal_workspace(ws)
            toml_path = ws / "crates" / crate / "Cargo.toml"
            toml_path.write_text(toml_path.read_text(encoding="utf-8") + dep_line + "\n", encoding="utf-8")
            errs = check_workspace(ws)
            assert any(expected in e for e in errs), f"expected '{expected}', got {errs}"

        # Negative case: source-level forbidden import
        ws_src = base / "neg_src"
        _make_minimal_workspace(ws_src)
        (ws_src / "crates" / "pm-router" / "src" / "lib.rs").write_text(
            "use pm_data::UnwiredRepository;\n", encoding="utf-8"
        )
        errs = check_workspace(ws_src)
        assert any("pm_data" in e for e in errs), f"expected pm_data import violation, got {errs}"

        # Negative case: pm-router source-level HTTP client import
        ws_reqwest = base / "neg_reqwest_src"
        _make_minimal_workspace(ws_reqwest)
        (ws_reqwest / "crates" / "pm-router" / "src" / "lib.rs").write_text(
            "use reqwest::Client;\n", encoding="utf-8"
        )
        errs = check_workspace(ws_reqwest)
        assert any("reqwest" in e for e in errs), f"expected reqwest import violation, got {errs}"

    print("check_rust_layers.py --self-test: OK (1 positive + 8 negative boundary checks passed)")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Verify ProofMesh Rust 3-layer boundaries")
    parser.add_argument(
        "--rust-root",
        type=Path,
        default=Path(__file__).resolve().parent.parent / "rust",
        help="Path to the rust/ workspace directory",
    )
    parser.add_argument("--self-test", action="store_true", help="Run built-in positive/negative self-tests")
    args = parser.parse_args(argv)

    if args.self_test:
        return run_self_test()

    errors = check_workspace(args.rust_root)
    if errors:
        print("Rust layer boundary violations detected:", file=sys.stderr)
        for err in errors:
            print(f"  - {err}", file=sys.stderr)
        return 1
    print(f"Rust 3-layer boundary check OK ({args.rust_root})")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
