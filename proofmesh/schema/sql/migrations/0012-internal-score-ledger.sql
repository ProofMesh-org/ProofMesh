-- #507 S1: internal score ledger (append-only, reversal-based rollback).
-- Sources distinguish floor / problem_pass / report / reversal so a split can
-- be traced back and reversed without deleting history.
CREATE TABLE IF NOT EXISTS internal_score_events (
    event_id TEXT PRIMARY KEY,
    source TEXT NOT NULL CHECK (source IN ('floor', 'problem_pass', 'report', 'reversal')),
    member_id TEXT NOT NULL,
    subject TEXT NOT NULL DEFAULT '',
    points DOUBLE PRECISION NOT NULL,
    ratio_snapshot DOUBLE PRECISION,
    reversal_of TEXT REFERENCES internal_score_events(event_id),
    idempotency_key TEXT UNIQUE,
    created_at DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS internal_score_events_member
    ON internal_score_events(member_id, created_at);