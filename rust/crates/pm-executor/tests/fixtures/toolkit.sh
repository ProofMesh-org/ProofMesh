#!/bin/sh
set -eu
[ "$#" = 9 ]
[ "$1" = "$PWD/Proof.lean" ]
[ "$2" = --repo ] && [ -d "$3" ]
[ "$4" = --module ] && [ "$5" = Conjectures.Demo.Test ]
[ "$6" = --rel-path ] && [ "$7" = lean/Conjectures/Demo/Test.lean ]
[ "$8" = --community-imports ] && [ "$9" = Conjectures.Demo.A,Conjectures.Demo.B ]
grep -q 'theorem Conjectures.Demo.Test :' "$1"
printf '%s\n' "$PWD" > "$3/guard-called"
case "$(cat "$3/guard-mode")" in
  success) echo checked ;;
  busy) ulimit -t 4; while :; do :; done ;;
  *) echo 'private diagnostic' >&2; exit 2 ;;
esac
