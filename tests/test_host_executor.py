import subprocess
import sys
from types import SimpleNamespace

from proofmesh.executor import is_remote


def test_executor_module_does_not_load_verifier_core():
    code = (
        "import sys, proofmesh.executor; "
        "assert 'proofmesh.verifier' not in sys.modules, sys.modules.keys(); "
        "assert 'proofmesh.verifier_pool' not in sys.modules, sys.modules.keys()"
    )
    result = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=30)
    assert result.returncode == 0, result.stderr


def test_verifier_contract_does_not_load_verifier_or_database():
    code = (
        "import sys, proofmesh.verifier_contract; "
        "loaded = [name for name in ('proofmesh.verifier', 'proofmesh.verifier_pool', 'proofmesh.db') "
        "if name in sys.modules]; "
        "assert not loaded, loaded"
    )
    result = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=30)
    assert result.returncode == 0, result.stderr


def test_is_remote_uses_mode_attribute():
    assert is_remote(SimpleNamespace(mode="remote"))
    assert not is_remote(SimpleNamespace(mode="local"))
    assert not is_remote(object())
