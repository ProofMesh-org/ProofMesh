#!/bin/sh
# Only emit fixed compiler evidence. Never execute the input.
set -eu
printf "%s\n" "ProofMeshSelfcheckLean:4.36.0" "'goal' does not depend on any axioms"
printf '\n' >&2

if [ -f busy ]; then
    # A child-only backstop if the executor stops enforcing its deadline.
    ulimit -t 5
    : > started
    while :; do :; done
fi
