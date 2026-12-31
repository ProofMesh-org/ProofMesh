-- A retired job is neither a verified proof nor an invitation to rerun.
-- Keep previously recorded denials replayable with their original meaning.
ALTER TABLE formal_compute_decisions
    ADD COLUMN retired BOOLEAN NOT NULL DEFAULT FALSE,
    ADD CONSTRAINT formal_compute_retired_not_approved CHECK (NOT (retired AND approved));

CREATE UNIQUE INDEX formal_compute_terminal
    ON formal_compute_decisions (job_id) WHERE approved OR retired;
