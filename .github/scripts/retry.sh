#!/usr/bin/env bash
# Run a command up to four times, for downloads that one network error breaks.
# The last try's output and exit status are what the caller sees.
#
# usage: retry.sh <command> [argument...]
set -euo pipefail

for wait in 5 15 45; do
  "$@" && exit
  echo "exit status $?, trying again in ${wait}s: $*" >&2
  sleep "$wait"
done
exec "$@"
