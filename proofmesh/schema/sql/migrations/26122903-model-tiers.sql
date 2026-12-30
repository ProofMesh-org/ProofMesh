-- One namespace for model IDs and aliases. An alias must point directly
-- at a canonical row; deleting that row removes all its aliases.
CREATE SEQUENCE pm_model_version;
CREATE TABLE pm_model_names (
    name TEXT PRIMARY KEY CHECK (name ~ '^[a-z0-9][a-z0-9.+:/-]{0,95}$'),
    ordinal BIGINT GENERATED ALWAYS AS IDENTITY,
    version BIGINT NOT NULL DEFAULT nextval('pm_model_version'),
    tier TEXT CHECK (tier IN ('S','A','B','C','U')),
    source TEXT CHECK (source IN ('catalog','routing_default','unknown','pattern',
                                   'reserved','override','routing_override')),
    canonical_id TEXT GENERATED ALWAYS AS (CASE WHEN tier IS NOT NULL THEN name END) STORED UNIQUE,
    alias_for TEXT REFERENCES pm_model_names(canonical_id) ON DELETE CASCADE,
    CHECK ((alias_for IS NULL AND tier IS NOT NULL AND source IS NOT NULL)
        OR (alias_for IS NOT NULL AND tier IS NULL AND source IS NULL))
);
CREATE INDEX pm_model_aliases ON pm_model_names(alias_for) WHERE alias_for IS NOT NULL;

-- Seed order also determines the examples returned by public summaries.
INSERT INTO pm_model_names(name, tier, source) VALUES
    ('gpt-6.2-astra', 'S', 'catalog'),
    ('gpt-6-astra', 'S', 'catalog'),
    ('gpt-6.1-sol', 'S', 'catalog'),
    ('gpt-6.2-sol', 'S', 'catalog'),
    ('claude-fable-5-2', 'S', 'catalog'),
    ('claude-mythos-5-2', 'S', 'catalog'),
    ('claude-opus-5-5', 'S', 'catalog'),
    ('claude-opus-5-6', 'S', 'catalog'),
    ('gemini-4-neon', 'S', 'catalog'),
    ('gemini-4-carbon', 'S', 'catalog'),
    ('gpt-6.1-terra', 'A', 'catalog'),
    ('claude-fable-5-1', 'A', 'catalog'),
    ('gpt-6-sol', 'A', 'catalog'),
    ('gpt-5.6-sol', 'A', 'catalog'),
    ('claude-sonnet-5-5', 'A', 'catalog'),
    ('claude-sonnet-5-6', 'A', 'catalog'),
    ('gemini-4-hydrogen', 'A', 'catalog'),
    ('gpt-5.5-pro', 'A', 'catalog'),
    ('claude-fable-5', 'A', 'catalog'),
    ('gemini-4-argon', 'A', 'catalog'),
    ('claude-opus-5', 'A', 'catalog'),
    ('gpt-5.5', 'A', 'catalog'),
    ('gpt-5.4-pro', 'B', 'catalog'),
    ('gpt-5.6-terra', 'B', 'catalog'),
    ('claude-opus-4-8', 'B', 'catalog'),
    ('gpt-6-luna', 'B', 'catalog'),
    ('gpt-5.4', 'B', 'catalog'),
    ('qwen4-max', 'B', 'catalog'),
    ('claude-haiku-5-5', 'B', 'catalog'),
    ('qwen3.8-max', 'B', 'catalog'),
    ('muse-spark-1-3', 'B', 'catalog'),
    ('gemini-3.7-flash', 'B', 'catalog'),
    ('claude-opus-4-7', 'B', 'catalog'),
    ('kimi-k3.1-pro', 'B', 'catalog'),
    ('muse-wonder', 'B', 'catalog'),
    ('deepseek-v4.1-flash-1214', 'B', 'catalog'),
    ('glm-5.3', 'C', 'catalog'),
    ('gemini-3.8-flash', 'C', 'catalog'),
    ('deepseek-v4.1-flash', 'C', 'catalog'),
    ('gpt-5.2', 'C', 'catalog'),
    ('claude-opus-4-6', 'C', 'catalog'),
    ('grok-4.6', 'C', 'catalog'),
    ('claude-sonnet-5', 'C', 'catalog'),
    ('deepseek-v4-pro', 'C', 'catalog'),
    ('qwen3.7-max', 'C', 'catalog'),
    ('gemini-3.5-flash', 'C', 'catalog'),
    ('kimi-k3', 'C', 'catalog'),
    ('kimi-k3.2-flash', 'C', 'catalog'),
    ('hy4', 'C', 'catalog'),
    ('chatgpt-dot', 'S', 'routing_default'),
    ('minimax-m4', 'A', 'routing_default'),
    ('minimax-m3.1-flash', 'U', 'routing_default'),
    ('minimax-m3', 'U', 'routing_default'),
    ('step-5', 'U', 'unknown'),
    ('step-5-preview', 'U', 'unknown'),
    ('glm-5.4', 'U', 'unknown'),
    ('muse-spark-1.3', 'B', 'pattern'),
    ('kimi-k3.1-pro-preview', 'B', 'pattern'),
    ('grok-4-6', 'C', 'pattern'),
    ('deepseek-flash-preview', 'C', 'pattern'),
    ('qwen3-max', 'U', 'reserved');

INSERT INTO pm_model_names(name, alias_for) VALUES
    ('gemini-neon', 'gemini-4-neon'),
    ('big-fat-fish-v4.1-flash', 'deepseek-v4.1-flash'),
    ('k3.1-pro', 'kimi-k3.1-pro'),
    ('tencent-hunyuan-hy', 'hy4'),
    ('hy4-preview', 'hy4'),
    ('deepseek-flash', 'deepseek-v4.1-flash'),
    ('gpt-6.2astra', 'gpt-6.2-astra');

-- The singleton serializes writes. Import completion is independent of
-- catalogue cardinality, including after deletion of the last model.
CREATE TABLE pm_model_import (
    singleton BOOLEAN PRIMARY KEY CHECK (singleton),
    imported_at TIMESTAMPTZ
);
INSERT INTO pm_model_import(singleton) VALUES (true);

-- Empty member denotes a global glob. Member rules are exact matches.
CREATE TABLE pm_model_rules (
    from_file BOOLEAN NOT NULL DEFAULT false,
    member_id TEXT NOT NULL,
    pattern TEXT NOT NULL,
    tier TEXT NOT NULL CHECK (tier IN ('S','A','B','C')),
    ordinal BIGINT GENERATED ALWAYS AS IDENTITY,
    PRIMARY KEY (from_file, member_id, pattern),
    CHECK (member_id = '' OR pattern !~ '[*?]')
);

CREATE TABLE pm_model_audit (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    actor TEXT NOT NULL CHECK (actor <> ''),
    changed_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    action TEXT NOT NULL CHECK (action IN ('put','delete')),
    model_id TEXT NOT NULL,
    tier TEXT,
    aliases TEXT[] NOT NULL
);
