#!/bin/sh
# Run through a per-test symlink. Keep all output in that test's temporary directory.
set -eu
case "$0" in
    */fake-engine-0.sh|*/fake-engine-3.sh) ;;
    *) exit 2 ;;
esac
printf '%s\n' "$@" > "${0%/*}/args.txt"
case "$0" in
    */fake-engine-3.sh) echo 'database is locked' >&2; exit 3 ;;
esac
