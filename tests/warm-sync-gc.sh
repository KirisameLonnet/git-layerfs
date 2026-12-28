#!/usr/bin/env bash
# Real-daemon end-to-end check for warm target sharing, online overlay shrink via sync, and gc.
. "$(dirname "$0")/lib.sh"

git init -qb main "$work/repo"
cd "$work/repo" || exit 2
printf 'target/\n' > .gitignore
printf 'pub fn v() -> u32 { 1 }\n' > lib.rs
git add .gitignore lib.rs
git commit -qm "add gitignore and lib"

echo "-- warm target/ sharing"
ok "add w1" git layerfs add "$work/w1" -b b1
mkdir -p "$work/w1/target/debug"
dd if=/dev/urandom of="$work/w1/target/debug/artifact.bin" bs=1048576 count=8 status=none
printf 'pub fn v() -> u32 { 999 }\n' > "$work/w1/lib.rs"
printf 'junk\n' > "$work/w1/untracked.tmp"

ok "warm from w1" git layerfs warm "$work/w1"
ok "w1 keeps its dirty tracked edit" grep -q "999" "$work/w1/lib.rs"
ok "w1 keeps its untracked file" test -f "$work/w1/untracked.tmp"

ok "add w2 from warm base" git layerfs add "$work/w2" -b b2
ok "w2 inherits warm target/ artifact" cmp -s "$work/w1/target/debug/artifact.bin" "$work/w2/target/debug/artifact.bin"
ok "w2 has clean tracked file from HEAD" grep -q "1" "$work/w2/lib.rs"
ok "w2 has no stray untracked file" test ! -e "$work/w2/untracked.tmp"
is "w2 git status is clean" "$(git -C "$work/w2" status --porcelain)" ""

echo "-- sync and online overlay shrink"
overlay_bytes() {
  find "$work/data/layerfs/home/sandbox/host/kept" -type f \( -name '*.sqlite' -o -name '*.sqlite-wal' \) -exec sh -c 'wc -c < "$1"' sh {} \; 2>/dev/null \
    | awk '{s+=$1} END{print s+0}'
}
dd if=/dev/urandom of="$work/w2/target/debug/delta1.bin" bs=1048576 count=12 status=none
if [ "$keeps" = 1 ]; then
  ok "sync skipped when below --min-mb" git layerfs sync "$work/w2" --min-mb 9999
else
  no "sync says that it cannot tell the size" git layerfs sync "$work/w2" --min-mb 9999
fi
before=$(overlay_bytes)
ok "sync w2 commits dirty overlay" git layerfs sync "$work/w2"
if [ "$keeps" = 1 ]; then
  shrunk=0
  now=$before
  for _ in $(seq 1 40); do
    now=$(overlay_bytes)
    if [ "$now" -lt 4194304 ]; then
      shrunk=1
      break
    fi
    sleep 0.25
  done
  ok "overlay shrank online after sync (before=$before, now=$now)" test "$shrunk" = 1
fi
is "w2 file size intact after sync" "$(size "$work/w2/target/debug/delta1.bin")" "12582912"

echo "-- gc squashes history, compacts Store, and remounts"
for _ in 2 3; do
  dd if=/dev/urandom of="$work/w2/target/debug/delta1.bin" bs=1048576 count=12 status=none
  ok "sync w2 round" git layerfs sync "$work/w2"
done
final_hash=$(sha256sum "$work/w2/target/debug/delta1.bin" | awk '{print $1}')
store_file=$(find "$work/data/layerfs/home/store" -name 'store.sqlite' | head -n 1)
store_before=$(size "$store_file")

ok "gc repo" git layerfs gc
ok "w1 still mounted after gc" is_mounted "$work/w1"
ok "w2 still mounted after gc" is_mounted "$work/w2"
is "w2 latest data intact after gc" "$(sha256sum "$work/w2/target/debug/delta1.bin" | awk '{print $1}')" "$final_hash"
ok "w1 dirty edit intact after gc" grep -q "999" "$work/w1/lib.rs"
if [ "$keeps" = 1 ]; then
  store_after=$(size "$store_file")
  ok "store shrank after gc compaction (before=$store_before, after=$store_after)" test "$store_after" -lt "$store_before"
fi
