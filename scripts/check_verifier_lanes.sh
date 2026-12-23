#!/usr/bin/env bash
# Public projection only. A busy worker still counts. Admission is checked
# directly against the authenticated queue by verifier-deploy on the operator side.
set -euo pipefail
lanes=${1-}
[[ -n "$lanes" ]] || exit 0
base=${2:?expected service origin}
kind='(AXIOMS|L2|BUILD_L1|BUILD_L2|CERTIFICATE)'
if [[ ! "$lanes" =~ ^$kind(,$kind)*$ ]] || ! jq -en --arg list "$lanes" \
    '$list|split(",")|length==(unique|length)' >/dev/null; then
  echo 'Expected a comma-separated list of distinct trusted delivery lanes' >&2
  exit 2
fi
if [[ "${3-}" == --validate-only ]]; then exit 0; fi
for attempt in 1 2 3 4 5 6; do
  if curl --silent --show-error --fail --compressed --max-time 12 \
      "${base%/}/api/cluster/live?public=1" |
      jq -e --arg list "$lanes" '
        .online.verifiers.capacity as $cap |
        all($list|split(",")[];
          $cap[.] as $lane |
          $lane.reported == true and ($lane.workers|type=="number" and .>=1)
        )' >/dev/null; then
    echo "Verified online delivery lanes: $lanes"
    exit 0
  fi
  if (( attempt < 6 )); then sleep 2; fi
done
echo "Missing reported workers for one or more required lanes: $lanes" >&2
exit 1
