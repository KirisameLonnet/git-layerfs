#!/usr/bin/env bash
# What is left of the user's work after reboots, failed mounts and folders that are not there.
# usage: [KEEPS=1] tests/reboots.sh <folder with layerfs and layerfs-daemon>
source "$(dirname "$0")/lib.sh"
# A `layerfs` that fails the call named in FAIL, such as "workspace mount".
cat > "$work/layerfs" <<SH
#!/usr/bin/env bash
if [ -n "\${FAIL:-}" ] && [ "\$1 \$2" = "\$FAIL" ]; then echo '{"error":"Failed","message":"injected"}' >&2; exit 1; fi
exec "$bin/layerfs" "\$@"
SH
chmod +x "$work/layerfs"; git config --global layerfs.program "$work/layerfs"
repo="$work/repo"; git init -q -b main "$repo"; cd "$repo" || exit 2
echo one > a; git add . && git commit -qm first
w="$work/w"
# The changes, or a clean checkout where LayerFS does not keep them.
work_of() { cat "$w/a" "$w/new" 2>/dev/null | xargs; }
want=$([ "$keeps" = 1 ] && echo "changed new" || echo one)
begin() { git layerfs add "$w" -b "$1" 2>/dev/null; echo changed > "$w/a"; echo new > "$w/new"; }
end() { ok "it can be removed" git layerfs remove --force "$w"; is "and leaves nothing in LayerFS" "$(kept)" 0; }

echo "-- a reboot"
begin r1; touch "$(git_dir "$w")/index.lock"; reboot
ok "mount --all" git layerfs mount --all
is "the work" "$(work_of)" "$want"
ok "Git is not locked" git -C "$w" add a
end

echo "-- mounts that fail after a reboot"
begin r2; reboot
for i in 1 2; do FAIL="workspace mount" no "mount $i fails" git layerfs mount "$w"; done
ok "then one works" git layerfs mount "$w"; is "the work" "$(work_of)" "$want"
end

echo "-- mounts that fail after a daemon died"
begin r3; kill_daemons
for i in 1 2; do FAIL="workspace mount" no "mount $i fails" git layerfs mount "$w"; done
ok "then one works" git layerfs mount "$w"; is "the work" "$(work_of)" "$want"
end

echo "-- detached by hand, used after a mount that was cut off"
begin r4; sync "$w/new"; fusermount3 -u "$w"
no "mount is refused while the daemon runs" git layerfs mount "$w"; kill_daemons
FAIL="workspace commit" no "the saved files are mounted, and the command is cut off" git layerfs mount "$w"
echo later > "$w/new"; reboot
ok "mount" git layerfs mount "$w"
[ "$keeps" = 1 ] && is "what was written since is there" "$(work_of)" "changed later"
is "the change that was saved is there" "$(cat "$w/a")" changed
end

echo "-- detached by hand, then removed"
begin r5; sync "$w/new"; fusermount3 -u "$w"
ok "remove --force while the daemon runs" git layerfs remove --force "$w"
is "it is gone" "$(registered "$w")$([ -e "$w" ] && echo folder)" 0
kill_daemons; git layerfs add "$w" -b r6 2>/dev/null; ok "the path can be used again" git layerfs remove "$w"
ok "prune ends what remove could not" git layerfs prune
is "nothing is left to end" "$(kept)$(ls .git/layerfs/removed)" 0

echo "-- another worktree is mounted first"
begin r7; git layerfs add "$work/other" -b other 2>/dev/null; reboot
ok "mount the other one" git layerfs mount "$work/other"
ok "remove the one that is not mounted" git layerfs remove --force "$w"
ok "remove the other one" git layerfs remove "$work/other"; is "nothing is left in LayerFS" "$(kept)" 0

echo "-- the folder is somewhere else"
mkdir "$work/p"; git layerfs add "$work/p/m" -b m 2>/dev/null; echo precious > "$work/p/m/new"; reboot
mv "$work/p" "$work/q"; ok "prune" git layerfs prune; mv "$work/q" "$work/p"
is "it is still registered" "$(registered "$work/p/m")" 1
ok "mount" git layerfs mount "$work/p/m"
[ "$keeps" = 1 ] && is "the work" "$(cat "$work/p/m/new")" precious
ok "remove" git layerfs remove --force "$work/p/m"

echo "-- names and settings"
ok "a dollar in the path" git layerfs add "$work/\${HOME}\$\$x" -b dollar
is "is only a dollar" "$(cat "$work/\${HOME}\$\$x/a")" one
mkdir -p "$work/config/git"; export XDG_CONFIG_HOME="$work/config"; echo '* text eol=crlf' > "$work/config/git/attributes"
ok "add under the user's own attributes" git layerfs add "$work/crlf" -b crlf
is "the files are converted" "$(wc -c < "$work/crlf/a")" 5
