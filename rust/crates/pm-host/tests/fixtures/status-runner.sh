#!/bin/sh
# Read a test-only script as data so parallel fork/exec cannot hit ETXTBSY.
set -eu
. ./scenario.sh
