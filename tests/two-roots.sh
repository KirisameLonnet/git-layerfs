#!/usr/bin/env bash
# Two programs with LayerFS data of their own take turns in one repository.
# usage: tests/two-roots.sh <folder with layerfs and layerfs-daemon>
# shellcheck source=tests/lib.sh
. "$(dirname "$0")/lib.sh"
other() { git -c layerfs.root="$work/other data" layerfs "$@"; }
branches() { ls .git/layerfs/removed .git/layerfs/homes/*/removed | grep -c '^w-' | xargs; }

git init -q -b main "$work/repo"; cd "$work/repo" || exit 2
for i in $(seq 200); do echo "file $i" > "f$i"; done; git add .; git commit -qm first
a1="$work/w t/a1"; a2="$work/w t/a2"; b1="$work/w t/b1"; b2="$work/w t/b2"

ok "the first adds one" git layerfs add -q -b a1 "$a1"
ok "the other adds one" other add -q -b b1 "$b1"
state=$(cat .git/layerfs/store.json .git/layerfs/homes/*/store.json)
ok "the first adds a second" git layerfs add -q -b a2 "$a2"
ok "the other adds a second" other add -q -b b2 "$b2"
is "both keep their Store" "$(cat .git/layerfs/store.json .git/layerfs/homes/*/store.json)" "$state"
is "all are mounted" "$(mounts)" 4
echo mine > "$b1/new"

no "the first cannot remove one of the other" git layerfs remove --force "$b1"
is "and says where its data is" "$(grep -c "$work/other data" "$work/log")" 1
is "it is still mounted" "$(cat "$b1/new")" mine
ok "sync leaves it alone" git layerfs sync --all
ok "the other saves it" other sync --all

for pid in $(daemons); do kill -STOP "$pid"; done
no "with LayerFS hanging nobody waits to learn whose it is" within 20 git layerfs remove --force "$b1"
is "and the answer is the same" "$(grep -c "$work/other data" "$work/log")" 1
no "nor for ever to remove one's own" within 60 git layerfs remove --force "$a1"
is "it says why" "$(grep -c 'does not answer' "$work/log")" 1
for pid in $(daemons); do kill -CONT "$pid"; done

reboot
no "after a reboot it is not removed either" git layerfs remove --force "$b1"
ok "the first mounts its own" git layerfs mount --all
is "and no other" "$(mounts)" 2
ok "prune keeps the rest" git layerfs prune
is "registered" "$(registered "$b1")$(registered "$b2")" 11
ok "the other mounts its own" other mount --all
is "all are mounted again" "$(mounts)" 4
is "with the saved files" "$(cat "$b1/new")" mine

mkdir "$work/dir"; ok "one in a folder" git layerfs add -q -b c "$work/dir/c"
mv "$work/dir" "$work/renamed"
ok "after that is renamed the library does not call it ordinary" env TEST_ROOT="$work/data" TEST_MOUNT="$work/renamed/c" \
  cargo test --locked --manifest-path "$here/Cargo.toml" --test library -- --ignored
is "one test ran" "$(grep -c '^test result: ok. 1 passed' "$work/log")" 1
mv "$work/renamed" "$work/dir"; ok "back in place it can be removed" git layerfs remove --force "$work/dir/c"

ok "the first removes one" git layerfs remove --force "$a1"
ok "the other removes one" other remove --force "$b1"
ok "the first gives space back" git layerfs prune
ok "and the other" other prune
is "no Branch is left to remove" "$(branches)" 0
ok "the first removes the last" git layerfs remove --force "$a2"
rm -rf "$b2" 2>/dev/null; reboot; chmod -R u+w "$work/other data"; rm -rf "$work/other data"
ok "a worktree whose data is gone is removed by force" git layerfs remove --force "$b2"
is "nothing is left" "$(git worktree list | wc -l | xargs)" 1
