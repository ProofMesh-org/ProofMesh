-- Migration 0025 (#1016): simplify identity layer to GitHub Web Session + pmt_ PAT.
ALTER TABLE IF EXISTS member_tokens DROP COLUMN IF EXISTS invite_id;
ALTER TABLE IF EXISTS member_tokens ADD COLUMN IF NOT EXISTS label TEXT NOT NULL DEFAULT '';
ALTER TABLE IF EXISTS member_tokens ADD COLUMN IF NOT EXISTS expires_at DOUBLE PRECISION;
ALTER TABLE IF EXISTS github_members DROP COLUMN IF EXISTS legacy_blocked;
DROP TABLE IF EXISTS invite_codes;
DROP TABLE IF EXISTS github_requests;
DROP TABLE IF EXISTS github_policy;
DROP TABLE IF EXISTS github_legacy_usage;
DROP TABLE IF EXISTS github_devices;
DROP TABLE IF EXISTS github_audit;
