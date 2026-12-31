# Staging Compose

Host, verifier and web use the existing per-repository SSH forced commands.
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

The root-owned .env records HOST_IMAGE, VERIFIER_IMAGE and WEB_IMAGE.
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
