CREATE TABLE IF NOT EXISTS verifier_modules (
    module_name TEXT NOT NULL, version_sha256 TEXT NOT NULL, source TEXT NOT NULL,
    toolchain TEXT NOT NULL, mathlib_rev TEXT, dependencies TEXT NOT NULL, static_imports TEXT NOT NULL,
    seq BIGSERIAL NOT NULL,
    PRIMARY KEY(module_name, version_sha256)
);
