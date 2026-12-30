-- Offline comparison only. Run on two isolated copies of the same snapshot
-- with the same PG16 schema and UTF-8 encoding. See OPERATIONS_AND_DEPLOYMENT.md.
-- Hash the typed row (including its keys and NULLs) before sorting. Keep only
-- fixed-size digests in the working set, never a concatenation of proof text.
WITH hashes(kind, digest) AS MATERIALIZED (
    SELECT 1, sha256(record_send(j)) FROM external_verification_jobs AS j
    UNION ALL
    SELECT 2, sha256(record_send(r)) FROM submission_receipts AS r
), buckets AS (
    -- Two-byte prefixes avoid building one table-sized string_agg value.
    SELECT kind, get_byte(digest, 0) * 256 + get_byte(digest, 1) AS bucket,
           count(*) AS n, sha256(string_agg(digest, ''::bytea ORDER BY digest)) AS bucket_hash
    FROM hashes
    GROUP BY kind, bucket
), totals AS (
    SELECT kind, sum(n)::bigint AS row_count,
           sha256(string_agg(int4send(bucket) || int8send(n) || bucket_hash,
                             ''::bytea ORDER BY bucket)) AS fingerprint
    FROM buckets
    GROUP BY kind
)
SELECT t.table_name, coalesce(s.row_count, 0) AS row_count,
       encode(coalesce(s.fingerprint, sha256(''::bytea)), 'hex') AS content_sha256
FROM (VALUES (1, 'external_verification_jobs'), (2, 'submission_receipts')) AS t(kind, table_name)
LEFT JOIN totals AS s USING (kind)
ORDER BY t.kind;
