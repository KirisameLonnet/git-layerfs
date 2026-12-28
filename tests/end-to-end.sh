#!/usr/bin/env bash
# Runs every command against a real LayerFS, in folders and Git settings of its own.
# usage: tests/end-to-end.sh <folder with layerfs and layerfs-daemon>
# shellcheck source=tests/lib.sh
source "$(dirname "$0")/lib.sh"

repo="$work/repo"; git init -q -b main "$repo"; cd "$repo" || exit 2
mkdir dir; echo one > dir/a; echo two > b; ln -s b link; printf '#!/bin/sh\n' > run; chmod +x run; echo target/ > .gitignore
git add . && git commit -qm first
echo three > c; git rm -q b link; git add . && git commit -qm second
printf '#!/bin/sh\necho "$@" > "%s/hook"\n' "$work" > .git/hooks/post-checkout; chmod +x .git/hooks/post-checkout

w1="$work/w t/one"; w2="$work/w t/two"
ok "add with the path before the options" git layerfs add "$w1" -b one --no-track main
is "its files are a clean checkout" "$(git -C "$w1" status --porcelain; ls "$w1" | xargs)" "c dir run"
is "its branch" "$(git -C "$w1" branch --show-current)" one
is "the post-checkout hook ran" "$(cat "$work/hook")" "$(printf '0%.0s' {1..40}) $(git rev-parse main) 1"
is "nothing follows on standard output" "$(git layerfs add "$work/w t/quiet" 2>/dev/null | wc -c | xargs)" 0
ok "add from an older commit, detached" git layerfs add --detach "$w2" main~1
is "files deleted since are back" "$(git -C "$w2" status --porcelain; ls "$w2" | xargs) $(readlink "$w2/link")" "b dir link run b"
ok "the executable bit is kept" test -x "$w2/run"
no "a branch that is checked out is refused" git layerfs add "$work/w t/again" one
is "and leaves no registration" "$(registered "$work/w t/again")" 0
no "an unsupported option is refused" git layerfs add --orphan "$work/w t/orphan"
is "list equals git worktree list" "$(git layerfs list --porcelain)" "$(git worktree list --porcelain)"
systemd-run --user --scope --quiet true 2>/dev/null &&
  is "the daemon runs outside the caller's cgroup" "$(for p in $(daemons); do cat "/proc/$p/cgroup"; done | grep -cvxF "$(cat /proc/self/cgroup)")" 1

echo "-- worktrees are apart"
echo changed > "$w1/c"; mkdir "$w1/target"; echo built > "$w1/target/x"
is "a change shows only there" "$(git -C "$w1" status --porcelain)$(ls "$w2" | grep -c target)" " M c0"
no "a changed worktree is not removed without --force" git layerfs remove "$w1"
is "and keeps its change" "$(cat "$w1/c")" changed
git -C "$w1" commit -qam third
ok "add after others moved on" git layerfs add "$work/w t/three" -b three one
is "it has the new commit and no build output" "$(cat "$work/w t/three/c") $(ls "$work/w t/three" | grep -c target)" "changed 0"

echo "-- busy, prune and moved folders"
(cd "$w2" && exec sleep 60) & holder=$!; sleep 0.3
no "a busy worktree is not removed" git layerfs remove --force "$w2"
is "and stays whole" "$(git -C "$w2" status --porcelain; registered "$w2")" 1
kill $holder; wait $holder 2>/dev/null
mkdir "$work/super"; ok "add below a folder" git layerfs add "$work/super/m" -b member main
echo precious > "$work/super/m/new"; mv "$work/super" "$work/trash"
no "prune reports a mount that moved" git layerfs prune
is "the moved mount keeps its files" "$(cat "$work/trash/m/new")$(registered "$work/super/m")" precious1
mv "$work/trash" "$work/super"
ok "remove --force" git layerfs remove "$work/super/m" --force
is "its folder and registration are gone" "$(ls "$work/super" | wc -l | xargs)$(registered "$work/super/m")" 00
ok "the same path and branch can be used again" git layerfs add "$work/super/m" member
ok "remove of a clean worktree" git layerfs remove "$work/super/m"
ok "an ordinary worktree is added" git worktree add "$work/plain" -b plain
ok "and removed through git layerfs" git layerfs remove "$work/plain"

echo "-- the daemon dies"
echo lost > "$w1/dir/a"; echo staged > "$w1/s"; git -C "$w1" add s
kill_daemons
no "a dead worktree is not removed without --force" git layerfs remove "$w1"
ok "mount --all" git layerfs mount --all
if [ "$keeps" = 1 ]; then
  is "all work is there" "$(cat "$w1/c" "$w1/dir/a" | xargs) $(git -C "$w1" status --porcelain | xargs)" "changed lost M dir/a A s"
  git -C "$w1" reset -q --hard
else
  is "committed work is there, and the state is clean" "$(cat "$w1/c") $(git -C "$w1" status --porcelain | wc -l | xargs)" "changed 0"
  ok "the staged file can still be read from the old index" env GIT_INDEX_FILE="$(echo "$(git_dir "$w1")"/before-mount-*/index)" git -C "$w1" cat-file -e :s
fi
ok "mount --all again changes nothing" git layerfs mount --all
kill_daemons
ok "remove --force of a dead worktree" git layerfs remove --force "$w2"
ok "mount of one worktree, from another folder" sh -c 'cd / && exec git layerfs mount "$1"' sh "$w1"
rmdir "$work/w t/quiet" 2>/dev/null || detach "$work/w t/quiet"; rmdir "$work/w t/quiet" 2>/dev/null
ok "prune passes a worktree whose folder is gone" git layerfs prune
is "it is kept, unless LayerFS has nothing of it" "$(registered "$work/w t/quiet")$(grep -c "files are still in LayerFS" "$work/log")" "$([ "$keeps" = 1 ] && echo 11 || echo 00)"
git layerfs remove --force "$work/w t/quiet" 2>/dev/null
is "it is no longer registered" "$(registered "$work/w t/quiet")" 0

echo "-- unmounted by hand while the daemon runs"
echo kept > "$w1/new"; sync "$w1/new"; unmount "$w1"
no "mount says why it cannot mount" git layerfs mount "$w1"
is "and names the reason" "$(grep -c "changes are saved" "$work/log")" 1
kill_daemons
ok "mount after the daemon ended" git layerfs mount "$w1"
is "the change was kept" "$(cat "$w1/new") $(git -C "$w1" status --porcelain)" "kept ?? new"
echo four > "$w1/c"; git -C "$w1" commit -qam fourth; echo more >> "$w1/new"
kill_daemons
ok "mount after one more death" git layerfs mount "$w1"
is "HEAD's files, and the untracked file" "$(cat "$w1/c" "$w1/new" | xargs) $(git -C "$w1" status --porcelain)" "four kept$([ "$keeps" = 1 ] && echo " more") ?? new"
ok "and it can be removed" git layerfs remove --force "$w1"

echo "-- many at once"
for i in 1 2 3 4 5 6; do git layerfs add "$work/p$i" -b "p$i" main >"$work/p$i.log" 2>&1 & done; wait
is "six adds in parallel" "$(for i in 1 2 3 4 5 6; do git -C "$work/p$i" status --porcelain --branch; done | xargs)" "## p1 ## p2 ## p3 ## p4 ## p5 ## p6"
for i in 1 2 3 4 5 6; do git layerfs remove "$work/p$i" >"$work/p$i.log" 2>&1 & done; wait
is "six removes in parallel" "$(git worktree list | grep -c '/p[1-6] ')" 0
