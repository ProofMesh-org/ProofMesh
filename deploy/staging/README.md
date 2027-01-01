# Staging Compose

Host, verifier, web and adapter use per-repository SSH forced commands.
The server accepts a full commit SHA or `compose-v1 SERVICE SHA` with the same
archive on stdin. The forced path selects the service. The receiver builds
local images with a pinned base and a fixed Dockerfile. No runner-supplied
Compose file, remote build recipe or Docker socket access is needed.

Install the reviewed files under root-owned /opt/proofmesh-staging on staging only.
Keep receive.py and dispatch executable. Validate sudoers with visudo and install
as /etc/sudoers.d/proofmesh-compose. Existing forced commands point to dispatch
via symlinks at /usr/local/bin/proofmesh-{host,verifier}-deploy and
/usr/local/libexec/proofmesh-web-deploy. Runtime configuration stays on the
machine. Never publish rendered Compose configuration or application env files.

The root-owned .env records HOST_IMAGE, VERIFIER_IMAGE, WEB_IMAGE and ADAPTER_IMAGE.
For initial provisioning use local placeholder tags, then feed verified archives
to receive.py SERVICE --bootstrap with SSH_ORIGINAL_COMMAND set to the SHA.
Bootstrap assumes an already migrated schema. It stops the corresponding
legacy daemon and restarts it on failed health checks. Route static locations
in the outer Nginx to 127.0.0.1:18780 after Web is healthy. Preserve API and
OAuth locations, SPA rewrites and cache headers. Disable old units after checks.

Routine pushes run the worker version check and host migration before replacing
the host. Keep migrations backwards compatible. A shared lock serializes image
changes. Compose waits for local health before committing .env. Failed local
checks reapply the old image. External smoke failures require operator review.
For manual rollback under the same .lock, replace only the affected .env value
with its SERVICE.previous image and run docker compose up -d --no-deps --wait
SERVICE. Verify the public origin and release SHA. Image rollback does not undo
database writes. Never use down -v. PostgreSQL, TLS, backups and observability
retain separate lifecycles. Inspect docker compose ps and the backup timers.

## Goldbach staging

Build the local runtime with `docker build -t pm-staging/goldbach-runtime:v1 - < Dockerfile.goldbach`.
Install the operator-managed staging fixtures under ./goldbach (goldbach-staging-cli
mode 0755 and goldbach-staging-site.py mode 0644). Keep them out of Git.
Start mock before adapter. It serves the loopback staging site on port 18799.
The adapter uses the existing SQLite and checkout directory /var/lib/proofmesh-adapter.
Keep the service UID and GID consistent with the files. Never run two writers.

The Adapter repo staging environment allows only dev. Its dedicated key must be
restricted to /usr/local/bin/proofmesh-adapter-deploy, a symlink to dispatch.
Use STAGING_ADAPTER_SSH_KEY, STAGING_ADAPTER_HOST and STAGING_ADAPTER_KNOWN_HOSTS.
The shared receiver installs only the verified adapter binary and checksum.
The host-local fixtures and runtime image are outside the CI archive.

For older databases verify project and Host origin independently before following
the adapter repository's documented bind-legacy migration. Stop the old writer
and back up the entire state directory first. A downgrade across this migration
requires restoring matching state. Container health checks do not prove roster
access. Check adapter logs and pending roster batches separately. Do not promote
the ordinary project token to administrator to resolve a roster failure.

## Optional Gemini gateway

Use a **separate** restricted staging key with forced command
`/usr/local/bin/proofmesh-gemini-deploy` (symlink to the reviewed dispatch).
Install the Gemini sudoers rule and receiver together. The key accepts only
Gemini releases. Keep existing service keys and Nginx routes unchanged.
Install the reviewed `deploy/gemini-staging/{Dockerfile,compose.yaml}` from
the Engine gateway PR under `/opt/proofmesh-staging/gemini/`, root-owned.
Follow that directory's README for the local .env, gateway.env and secrets.
The shared lock protects this separate Compose project. The gateway tag
hashes the installed Dockerfile and unpacked runtime so unrelated Host commits
leave in-memory grants intact. The previous tag is in gemini/gemini.previous.

After draining the legacy unit, an operator can bootstrap from a verified
dev artifact under /opt/proofmesh-staging with
`SSH_ORIGINAL_COMMAND="compose-v1 gemini $SHA" ./receive.py gemini --bootstrap < "$ARCHIVE"`.
The operator handles stopping and restoring the legacy unit. Enable the workflow
only after public discovery and the anonymous MCP challenge pass. For an image
rollback under .lock, restore GEMINI_IMAGE in gemini/.env from gemini.previous
and run `docker compose --env-file gemini/.env -f gemini/compose.yaml up -d --no-deps --wait gemini`.
