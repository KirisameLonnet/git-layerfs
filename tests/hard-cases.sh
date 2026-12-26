#!/usr/bin/env bash
# Commands killed at each step, stopped merges, submodules, and moved or linked folders.
# usage: tests/hard-cases.sh <folder with layerfs and layerfs-daemon>
# shellcheck source=tests/lib.sh
source "$(dirname "$0")/lib.sh"

# Stands in for `layerfs`. It kills its caller before or after the call that DIE names.
cat > "$work/layerfs" <<SH
#!/usr/bin/env bash
call="\$1 \$2"
[ "\${DIE:-}" = "before \$call" ] && { kill -9 \$PPID; exit 1; }
"$bin/layerfs" "\$@"; code=\$?
[ "\${DIE:-}" = "after \$call" ] && kill -9 \$PPID
exit \$code
SH
chmod +x "$work/layerfs"; git config --global layerfs.program "$work/layerfs"
git config --global protocol.file.allow always
dies() { local when=$1; shift; ( DIE="$when" "$@" ) >"$work/log" 2>&1; is "killed $when" $? 137; }

repo="$work/repo"; git init -q -b main "$repo"; cd "$repo" || exit 2
echo one > a; git add . && git commit -qm first
git layerfs add "$work/other" 2>/dev/null; echo mine > "$work/other/mine"

echo "-- add is killed"
for when in "before branch fork" "after branch fork" "after workspace mount" "before workspace commit" "after workspace commit"; do
  dies "$when" git layerfs add "$work/x" -b x
  no "mount does not call it ready" git layerfs mount "$work/x"
  ok "prune cleans up" git layerfs prune
  is "nothing is left" "$(registered "$work/x")$([ -e "$work/x" ] && echo folder)" 0
  git branch -qD x 2>/dev/null
done
git worktree add -q --no-checkout --lock --reason git-layerfs "$work/x" -b x
ok "remove of a registration without a record" git layerfs remove --force "$work/x"
is "nothing is left" "$(registered "$work/x")$([ -e "$work/x" ] && echo folder)" 0

echo "-- remove is killed"
for when in "before workspace unmount" "after workspace unmount" "after branch remove"; do
  git layerfs add "$work/y" 2>/dev/null
  dies "$when" git layerfs remove --force "$work/y"
  ok "remove finishes it" git layerfs remove --force "$work/y"
  is "nothing is left" "$(registered "$work/y")$([ -e "$work/y" ] && echo folder)" 0
  git branch -qD y
done

echo "-- mount is killed"
w="$work/w"; git layerfs add "$w" 2>/dev/null; echo two > "$w/a"; git -C "$w" commit -qam second
kill_daemons; dies "after workspace mount" git layerfs mount "$w"
ok "mount finishes the checkout" git layerfs mount "$w"
is "HEAD's files" "$(cat "$w/a") $(git -C "$w" status --porcelain)" "two "
touch "$(git_dir "$w")/index.lock"; kill_daemons
ok "a lock left by a killed git is moved away" git layerfs mount "$w"
is "HEAD's files" "$(cat "$w/a") $(git -C "$w" status --porcelain)" "two "
is "Git works in it" "$(git -C "$w" add a 2>&1)" ""
echo three > "$w/a"; sync "$w/a"; fusermount3 -u "$w"
dies "after workspace commit" git layerfs mount "$w"
kill_daemons; ok "mount brings back the saved change" git layerfs mount "$w"
is "the change" "$(cat "$w/a")" three
git -C "$w" commit -qam third; kill_daemons; ok "mount after another death" git layerfs mount "$w"
is "nothing looks reverted" "$(cat "$w/a") $(git -C "$w" status --porcelain)" "three "

echo "-- a merge had stopped"
git -C "$w" checkout -qb side HEAD~1; echo side > "$w/a"; echo new > "$w/sidefile"; git -C "$w" add .; git -C "$w" commit -qm side
git -C "$w" checkout -q w; git -C "$w" merge -q side >/dev/null 2>&1
is "it stopped" "$(git -C "$w" status --porcelain a)" "UU a"
kill_daemons; ok "mount" git layerfs mount "$w"
no "no merge can be concluded without the other side" git -C "$w" commit -m merged
[ "$keeps" = 1 ] && is "and it is as it had stopped" "$(git -C "$w" status --porcelain a)" "UU a"
is "the branch does not count as merged" "$(git -C "$w" branch --no-merged | xargs)" side

echo "-- submodules"
git init -q -b main "$work/sub"; echo s > "$work/sub/s"; git -C "$work/sub" add .; git -C "$work/sub" commit -qm sub
git -C "$w" submodule --quiet add "$work/sub" sub; git -C "$w" commit -qam submodule
no "a worktree with a submodule is not removed without --force" git layerfs remove "$w"
is "it is whole" "$(cat "$w/sub/s")" s
ok "with --force it is" git layerfs remove --force "$w"

echo "-- linked and moved folders"
mkdir "$work/real"; ln -s "$work/real" "$work/link"
ok "add at a link" git layerfs add "$work/link" -b linked main
echo change > "$work/link/a"; ok "mount --all" git layerfs mount --all
is "the change stays" "$(cat "$work/real/a")" change
ok "remove by the real path" git layerfs remove --force "$work/real"; rm "$work/link"
mkdir "$work/super"; git layerfs add "$work/super/m" 2>/dev/null; mv "$work/super" "$work/trash"
find "$work/trash/m" -mindepth 1 -delete
no "prune keeps a moved mount, also an empty one" git layerfs prune
is "it is registered" "$(registered "$work/super/m")" 1
no "so does remove --force" git layerfs remove --force "$work/super/m"
mv "$work/trash" "$work/super"; ok "back in place it can be removed" git layerfs remove --force "$work/super/m"
printf '#!/bin/sh\ngit layerfs prune && touch "%s/hook"\n' "$work" > .git/hooks/post-checkout; chmod +x .git/hooks/post-checkout
ok "a hook can call git layerfs" timeout 20 git layerfs add "$work/hooked"
ok "and did" test -e "$work/hook"; rm .git/hooks/post-checkout

echo "-- conversion"
printf '1\n2\n' > a; git commit -qam lf; git layerfs add --detach "$work/lf" 2>/dev/null
echo 'a text eol=crlf' > .gitattributes; git add .; git commit -qm crlf
ok "add after attributes changed" git layerfs add --checkout --detach "$work/crlf"
is "the file has the new line ends" "$(grep -c $'\r' "$work/crlf/a")" 2

echo "-- the repository moves, the data goes"
git layerfs mount --all 2>/dev/null; echo mine > "$work/other/mine"
cd "$work" && mv repo moved && cd moved && git worktree repair >/dev/null 2>&1
ok "mount finds the worktree" git layerfs mount "$work/other"
is "its file" "$(cat "$work/other/mine")" mine
ok "add uses the same Store" git layerfs add "$work/more"
ok "remove" git layerfs remove "$work/more"
cp -r "$work/moved" "$work/copy"
(cd "$work/copy" && git layerfs prune; git layerfs remove --force "$work/other") >"$work/copy.log" 2>&1
is "a copy does not touch the worktrees of the original" "$(cat "$work/other/mine")" mine
ok "mount in the original still works" git layerfs mount "$work/other"
is "its file" "$(cat "$work/other/mine")" mine
kill_daemons; for m in other lf crlf hooked; do fusermount3 -uz "$work/$m"; done; rm -rf "$work/data"
ok "add after the LayerFS data was deleted" git layerfs add "$work/fresh"
no "mount says that the old data is gone" git layerfs mount "$work/other"
ok "remove --force of a worktree without data" git layerfs remove --force "$work/other"
echo '{' > "$(git_dir "$work/fresh")/layerfs.json"
ok "a damaged record stops no other worktree" git layerfs add "$work/last"
