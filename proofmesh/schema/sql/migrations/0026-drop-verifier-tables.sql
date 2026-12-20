-- Migration 0026 (#985 / #1018): drop built-in Verifier queue, worker, admission,
-- metrics, certificate, and module-build tables after cutover to external
-- ProofMesh-Verifier. Historical migrations 0001-0025 remain immutable.
DROP TABLE IF EXISTS verification_attempt_receipts CASCADE;
DROP TABLE IF EXISTS verification_attempts CASCADE;
DROP TABLE IF EXISTS verification_jobs CASCADE;
DROP TABLE IF EXISTS public_verification_jobs CASCADE;
DROP TABLE IF EXISTS certificate_jobs CASCADE;
DROP TABLE IF EXISTS module_build_jobs CASCADE;
DROP TABLE IF EXISTS verifier_modules CASCADE;
DROP TABLE IF EXISTS proofmesh_metrics CASCADE;
DROP TABLE IF EXISTS verifier_member_circuits CASCADE;
DROP TABLE IF EXISTS verifier_consistency CASCADE;
DROP TABLE IF EXISTS verification_result_cache CASCADE;
DROP TABLE IF EXISTS verifier_admission_challenges CASCADE;
DROP TABLE IF EXISTS verifier_admissions CASCADE;
DROP TABLE IF EXISTS verifier_inventory_parts CASCADE;
DROP TABLE IF EXISTS verifier_health_events CASCADE;
DROP TABLE IF EXISTS verifier_member_cooldowns CASCADE;
DROP TABLE IF EXISTS verifier_legacy_handoffs CASCADE;
DROP TABLE IF EXISTS verifier_workers CASCADE;
DROP TABLE IF EXISTS verifier_worker_instances CASCADE;
DROP TABLE IF EXISTS verifier_worker_owners CASCADE;
DROP TABLE IF EXISTS verifier_host CASCADE;
DROP FUNCTION IF EXISTS capture_verification_event() CASCADE;
DROP FUNCTION IF EXISTS capture_terminal_job() CASCADE;
