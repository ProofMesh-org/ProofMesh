#!/bin/sh
set -eu
[ "$*" = 'catalogue-status --problem goldbach' ]
[ -z "${PROOFMESH_DATABASE_URL:-}" ]
case "$GOLDBACH_SITE" in http://127.0.0.1:*) ;; *) exit 1 ;; esac
printf '%s\n' 'private-marker' >&2
printf '%s\n' '{"gaps":[{"id":"L-demo","proved":true},{"id":"L-missing","proved":false}]}'
