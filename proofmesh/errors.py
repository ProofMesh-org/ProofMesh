"""Small shared exceptions that must not pull in verifier internals."""


class LeaseConflict(ValueError):
    pass
