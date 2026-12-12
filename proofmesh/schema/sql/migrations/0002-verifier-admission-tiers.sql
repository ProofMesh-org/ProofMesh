
        ALTER TABLE IF EXISTS verifier_admissions DROP CONSTRAINT IF EXISTS verifier_admissions_tier_check;
        UPDATE verifier_admissions SET tier='basic' WHERE tier='shared';
        UPDATE verifier_admissions SET tier='heavy' WHERE tier='advanced';
        ALTER TABLE IF EXISTS verifier_admissions DROP COLUMN IF EXISTS image;
        ALTER TABLE IF EXISTS verifier_admissions
            ADD CONSTRAINT verifier_admissions_tier_check CHECK (tier IN ('basic','heavy'));
    