"""Timeout parsing shared by Host and Worker entry points."""

import os


def configured_timeout(value, name, fallback):
    if value is None:
        try:
            value = int(os.environ.get("PROOFMESH_" + name.upper(), fallback))
        except ValueError as exc:
            raise ValueError(f"{name} must be a positive integer") from exc
    if type(value) is not int or value < 1:
        raise ValueError(f"{name} must be a positive integer")
    return value
