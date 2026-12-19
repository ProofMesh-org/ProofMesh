#!/usr/bin/env bash
# Compatibility entry point. The refresh flow now covers the nine R5/R6 kits,
# validates a candidate before replacing the published snapshot, keeps OUT.prev,
# and supports --rollback. See refresh_toolkit_snapshot.sh.
set -euo pipefail
exec "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/refresh_toolkit_snapshot.sh" "$@"
