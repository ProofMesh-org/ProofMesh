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
       floor((extract(epoch FROM CURRENT_TIMESTAMP)::float8 - max(updated_at)) / 86400) AS latest_update_days_ago,
       -- Compare raw text bytes with stored sizes. Out-of-line values can be uncompressed.
       sum(octet_length(payload_json)) AS payload_text_bytes,
       sum(octet_length(verifier_request_json)) AS request_text_bytes,
       coalesce(sum(octet_length(result_json)), 0) AS result_text_bytes,
       count(pg_column_compression(payload_json)) AS compressed_payloads,
       count(pg_column_compression(verifier_request_json)) AS compressed_requests,
       count(pg_column_compression(result_json)) AS compressed_results
FROM external_verification_jobs
GROUP BY operation, status, pending, created_days_ago
ORDER BY operation, status, pending, created_days_ago;
