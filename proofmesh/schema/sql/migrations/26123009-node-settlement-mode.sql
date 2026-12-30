ALTER TABLE nodes
    ADD COLUMN IF NOT EXISTS settlement_mode TEXT;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'nodes_settlement_mode_check'
          AND conrelid = 'nodes'::regclass
    ) THEN
        ALTER TABLE nodes
            ADD CONSTRAINT nodes_settlement_mode_check
            CHECK (settlement_mode IN ('legacy', 'microservice')) NOT VALID;
    END IF;
END $$;
