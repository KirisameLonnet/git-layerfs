#!/usr/bin/env bash
# Runs the test scripts at the same time and shows what failed.
# usage: [KEEPS=1] tests/all.sh <folder with layerfs and layerfs-daemon>
# KEEPS=1 says that this LayerFS keeps uncommitted changes when its daemon is killed.
cd "$(dirname "$0")" || exit 2
names="end-to-end hard-cases reboots warm-sync-gc after-sync shared-store two-roots real-use"
logs=$(mktemp -d); trap 'rm -rf "$logs"' EXIT; pids=(); code=0
for name in $names; do ( ./$name.sh "$1" >"$logs/$name" 2>&1; code=$?; echo "after $SECONDS s" >>"$logs/$name"; exit $code ) & pids+=($!); done
for pid in "${pids[@]}"; do wait "$pid" || code=1; done
for name in $names; do echo "== $name: $(grep -c '^ok' "$logs/$name") ok"; grep -v '^ok' "$logs/$name"; done
exit $code
