#!/bin/sh
set -eu
test "$#" = 2
test "$1" = status
test "$2" = --json
IFS= read -r reply < response
printf '%s\n' "$reply"
case "$PWD" in
    */timeout) exec /bin/sleep 5 ;;
    */refused) exit 9 ;;
esac
