-- #507 DBA-run script: isolate the runtime DB role from the migration owner.
--
-- This is NOT a migration and is never executed by the application. Run it
-- manually as the migration owner (or a superuser) after the schema exists:
--
--   psql "postgresql://<owner>:<password>@<host>/<db>" \
--     -v schema=public -v runtime=proofmesh_app -v owner=proofmesh_owner \
--     -f docs/sql/507-internal-score-ledger-roles.sql
--
-- The runtime role is assumed to already exist and to be distinct from the
-- schema/table owner (the role that runs migrations). Create it out of band:
--
--   CREATE ROLE proofmesh_app LOGIN PASSWORD '<secret>';
--
-- After this script the runtime role can read and append internal score
-- events but cannot UPDATE, DELETE or TRUNCATE them; the append-only triggers
-- in migration 0012 remain as a second line of defence.
\set ON_ERROR_STOP on

BEGIN;

-- The runtime role must be able to resolve objects in the schema (the pool
-- after_connect checks has_schema_privilege(USAGE) and fails without it).
GRANT USAGE ON SCHEMA :"schema" TO :"runtime";

-- Normal runtime DML on the other tables of the deployment schema.
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA :"schema" TO :"runtime";
GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA :"schema" TO :"runtime";

-- Migration bookkeeping is owner-only: the runtime role may read it but must
-- not write migration state.
REVOKE INSERT, UPDATE, DELETE, TRUNCATE ON TABLE :"schema".schema_migrations FROM :"runtime";

-- The ledger is append-only for the runtime role: SELECT + INSERT only.
GRANT SELECT, INSERT ON TABLE :"schema".internal_score_events TO :"runtime";
REVOKE UPDATE, DELETE, TRUNCATE ON TABLE :"schema".internal_score_events FROM :"runtime";

-- Future tables created by the migration owner keep the same runtime DML, but
-- the ledger restriction must be re-applied explicitly for any new ledger.
-- FOR ROLE :"owner" is required when this script runs as a superuser.
ALTER DEFAULT PRIVILEGES FOR ROLE :"owner" IN SCHEMA :"schema"
    GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO :"runtime";
ALTER DEFAULT PRIVILEGES FOR ROLE :"owner" IN SCHEMA :"schema"
    GRANT USAGE, SELECT ON SEQUENCES TO :"runtime";

COMMIT;

-- Verification (run separately; expect t / f / f / f):
--   SELECT has_table_privilege(:'runtime', :'schema' || '.internal_score_events', 'SELECT') AS can_select,
--          has_table_privilege(:'runtime', :'schema' || '.internal_score_events', 'UPDATE') AS can_update,
--          has_table_privilege(:'runtime', :'schema' || '.internal_score_events', 'DELETE') AS can_delete,
--          has_table_privilege(:'runtime', :'schema' || '.internal_score_events', 'TRUNCATE') AS can_truncate;
--   SELECT has_table_privilege(:'runtime', :'schema' || '.runtime_settings', 'UPDATE') AS can_update_runtime;
