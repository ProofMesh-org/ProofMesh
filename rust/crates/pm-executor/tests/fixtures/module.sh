#!/bin/sh
# Fixed evidence only. No input is executed.
set -eu
cat >/dev/null
printf '%s\n' "$$" > leader
case "$(cat scenario)" in
  busy) ulimit -t 5; while :; do :; done ;;
  bad) echo "'one' depends on axioms: [sorryAx]" ;;
  partial) ;;
  duplicate) echo "'one' depends on axioms: [sorryAx]"; echo "'one' does not depend on any axioms" ;;
  error) echo '<stdin>:1:1: error: malformed success' ;;
  ok) echo "'one' does not depend on any axioms" ;;
  *) exit 2 ;;
esac
echo "'two' does not depend on any axioms"
echo 'ProofMeshSelfcheckLean:4.36.0'
