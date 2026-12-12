#!/bin/sh
# Synthetic checkout only. No network or account access.
set -eu
[ "$GOLDBACH_SITE" = https://fixture.invalid ]
[ -z "${PROOFMESH_DATABASE_URL-}${GH_TOKEN-}" ]
mode=$(cat .git/scenario)
echo "$1" >> .git/calls
echo private-canary >&2
case "$*" in
  'status --json')
    if [ ! -e .git/sent ]; then
      echo '{"gap":"L-demo","kind":"prove","handle":"team","state":"working"}'
    elif [ "$mode" = malformed ]; then
      echo '{"changed":true}'
    else
      [ "$mode" != disconnect ] || mode=accepted
      printf '{"gap":"L-demo","kind":"prove","handle":"team","state":"%s","submission_id":"receipt"}\n' "$mode"
    fi ;;
  'submit --model demo --harness other')
    [ "$mode" != failed ] || exit 1
    touch .git/sent
    sed "s/}$/ ,\"requested\":{\"head\":\"$(git rev-parse HEAD)\",\"uploaded\":true,\"submission_id\":\"receipt\"}}/" .git/goldbach-lease.json > .git/next
    mv .git/next .git/goldbach-lease.json
    [ "$mode" != disconnect ] || exit 1 ;;
  *) exit 2 ;;
esac
