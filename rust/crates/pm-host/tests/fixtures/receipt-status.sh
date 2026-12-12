#!/bin/sh
set -eu
[ "$#" = 2 ] && [ "$1" = status ] && [ "$2" = --json ] || exit 90
[ -z "${PROOFMESH_DATABASE_URL:-}" ] || exit 91
[ "$GOLDBACH_SITE" = 'https://synthetic.invalid/desk' ] || exit 92
printf 'status\n' >> calls
if [ -e changed ]; then printf '%s' '{"requested":{}}' > .git/goldbach-lease.json; fi
if [ -e malformed ]; then printf 'synthetic-private-marker'; exit 0; fi
if [ -e unavailable ]; then printf 'synthetic-private-marker' >&2; exit 1; fi
cat response
