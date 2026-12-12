
        ALTER TABLE IF EXISTS verifier_workers ADD COLUMN IF NOT EXISTS hardware JSONB;
        ALTER TABLE IF EXISTS verifier_workers ADD COLUMN IF NOT EXISTS hardware_at DOUBLE PRECISION;
    