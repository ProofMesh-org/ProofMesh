"""Pure Goldbach certificate constants shared by Host queue code.

This module must not import :mod:`proofmesh.goldbach`, which pulls in the local
Lean/Docker compiler, or the verifier environment.
"""

import re


MODULE = re.compile(r"Conjectures\.[A-Z][A-Za-z0-9]*\.[A-Z][A-Za-z0-9]*")
DEPENDENCY = re.compile(r"[A-Za-z][A-Za-z0-9_]*(?:\.[A-Za-z][A-Za-z0-9_]*)*")
KPROOF_MAGIC = b"KPRF\x01"
# Goldbach-Proofs/goldbach-proofs-cli, goldbach_cli/lean_guard.py (Desk submit).
MAX_SOURCE_FILE_BYTES = 128 * 1024
MAX_BUNDLE_BYTES = 16 * 1024 * 1024
MAX_BUNDLE_FILES = 128
MAX_KPROOF_BYTES = 8 * 1024 * 1024
