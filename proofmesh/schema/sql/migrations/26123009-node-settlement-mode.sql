ALTER TABLE nodes
    ADD COLUMN IF NOT EXISTS settlement_mode TEXT
        CHECK (settlement_mode IN ('legacy', 'microservice'));
