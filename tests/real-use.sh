#!/usr/bin/env bash
# Things that depend on how the system mounts LayerFS, and a real build.
# usage: [KEEPS=1] tests/real-use.sh <folder with layerfs and layerfs-daemon>
source "$(dirname "$0")/lib.sh"
repo="$work/repo"; git init -q -b main "$repo"; cd "$repo" || exit 2
printf 'target\nCargo.lock\n' > .gitignore; echo one > a; mkdir src; echo 'fn main() { println!("built"); }' > src/main.rs
printf '[package]\nname = "x"\nversion = "0.1.0"\nedition = "2021"\n' > Cargo.toml
echo accent > "$(printf 'caf\303\251')"; git add .; git commit -qm first
w="$work/w"; status() { git -C "$w" status --porcelain | xargs; }

echo "-- the mount"
is "nothing is mounted before" "$(mounts) $(daemons | wc -l | xargs)" "0 0"
ok "add" git layerfs add "$w" -b one
is "one mount and one daemon" "$(mounts) $(daemons | wc -l | xargs)" "1 1"; ok "it is the worktree" is_mounted "$w"
is "Git sees no change" "$(status)" ""

echo "-- names"
is "a name with an accent" "$(cat "$w/$(printf 'caf\303\251')")" accent
git -C "$w" mv a A; is "a name in other letters" "$(cd "$w" && echo [aA]) $(status)" "A R a -> A"; git -C "$w" mv A a
if [ $macos = 1 ]; then
  xattr -w com.example.test value "$w/a"; echo new > "$work/tagged"; xattr -w com.example.test value "$work/tagged"; /bin/cp "$work/tagged" "$w/tagged"
  is "attributes leave no files of their own for Git" "$(status)" "?? tagged"
  rm -f "$w/tagged" "$w"/._*
fi

echo "-- a build"
if command -v cargo >/dev/null; then
  ok "cargo build" cargo build --offline --manifest-path "$w/Cargo.toml"
  is "the program runs" "$("$w/target/debug/x")" built; is "Git sees no change" "$(status)" ""
  ok "warm" git layerfs warm "$w"; ok "add" git layerfs add "$work/w2" -b two
  is "the other one has the program" "$("$work/w2/target/debug/x")" built
  same() { (cd "$1" && find target -type f | sort | while read -r f; do mtimes "$f"; done); }
  is "with the times of the files" "$(same "$work/w2")" "$(same "$w")"
  rm -rf "$w/target"; is "it can be deleted" "$(ls "$w/target" 2>/dev/null)" ""; is "the other one still has it" "$("$work/w2/target/debug/x")" built
fi

echo "-- many files"
mkdir "$w/many"; for i in $(seq 1500); do echo "$i" > "$w/many/$i"; done; git -C "$w" add many; git -C "$w" commit -qm many
ok "sync" git layerfs sync "$w"; is "they are there" "$(cat "$w"/many/* | sort -n | tail -1) $(ls "$w/many" | wc -l | xargs)" "1500 1500"

if [ $macos = 1 ]; then
  echo "-- the daemon does not answer for a while"
  echo unwritten > "$w/slow"; for pid in $(daemons); do kill -STOP "$pid"; done
  no "mount leaves it alone" git layerfs mount "$w"; is "and says why" "$(grep -c "does not answer" "$work/log")" 1
  for pid in $(daemons); do kill -CONT "$pid"; done; sleep 2
  is "nothing is lost" "$(cat "$w/slow")" unwritten; ok "mount" git layerfs mount "$w"; rm "$w/slow"
fi

echo "-- the daemon dies"
exec 9< "$w/a"; kill_daemons; is "it is gone" "$(daemons | wc -l | xargs)" 0; ok "its mount is still there" is_mounted "$w"
SECONDS=0; ok "mount" git layerfs mount --all; is "without waiting for the old one" "$((SECONDS < 7))" 1; exec 9<&-
is "the files" "$(cat "$w/a") $(cat "$w"/many/* | wc -l | xargs) $(status)" "one 1500 "
is "all have a mount and share a daemon" "$(mounts) $(daemons | wc -l | xargs)" "$(git layerfs list | tail -n +2 | wc -l | xargs) 1"
[ -d "$work/w2" ] && ok "remove" git layerfs remove --force "$work/w2"
ok "remove" git layerfs remove "$w"; is "nothing is mounted" "$(mounts)" 0
