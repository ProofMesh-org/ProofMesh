-- PG16, one read-only snapshot. See OPERATIONS_AND_DEPLOYMENT.md for usage.
-- Group by rolling 24 h windows since creation, even after a later settlement.
-- Measure stored values directly, without extracting or exporting JSON bodies.
SELECT CURRENT_TIMESTAMP AS as_of, operation, status, pending,
       floor((extract(epoch FROM CURRENT_TIMESTAMP)::float8 - created_at) / 86400) AS created_days_ago,
       count(*) AS jobs,
       sum(pg_column_size(payload_json)) AS payload_bytes,
       max(pg_column_size(payload_json)) AS max_payload_bytes,
       sum(pg_column_size(verifier_request_json)) AS request_bytes,
       coalesce(sum(pg_column_size(result_json)), 0) AS result_bytes,
       count(result_json) AS jobs_with_result,
       floor((extract(epoch FROM CURRENT_TIMESTAMP)::float8 - max(updated_at)) / 86400) AS latest_update_days_ago
FROM external_verification_jobs
GROUP BY operation, status, pending, created_days_ago
ORDER BY operation, status, pending, created_days_ago;
