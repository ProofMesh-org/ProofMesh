"""Host-side verifier executor selection without importing Lean at module load."""

from typing import Any, Protocol, runtime_checkable


@runtime_checkable
class VerifierExecutor(Protocol):
    """The small surface Host code needs from a local or remote executor."""

    backend: str
    mode: str


def default_verifier(*args, **kwargs) -> Any:
    from .verifier import Verifier
    return Verifier(*args, **kwargs)


def local_verifier(*args, **kwargs) -> Any:
    from .verifier import Verifier
    return Verifier(*args, **kwargs)


def remote_verifier(*args, **kwargs) -> Any:
    from .verifier_pool import RemoteVerifier
    return RemoteVerifier(*args, **kwargs)


def is_remote(executor) -> bool:
    return getattr(executor, "mode", None) == "remote"
