#!/usr/bin/env bash
# `layerfs.allowOther`. Linux only; root enters the mount, so it needs `sudo` without a password
# and the line user_allow_other in /etc/fuse.conf. Without that line LayerFS has to refuse.
# usage: tests/other-users.sh <folder with layerfs and layerfs-daemon>
source "$(dirname "$0")/lib.sh"
git init -q -b main "$work/repo"; cd "$work/repo" || exit 2; echo one > a; git add .; git commit -qm first
git config layerfs.allowOther true
if grep -qx user_allow_other /etc/fuse.conf; then
  ok "add" git layerfs add "$work/w"; is "root can read it" "$(sudo -n cat "$work/w/a")" one
  git config layerfs.allowOther false; ok "add without it" git layerfs add "$work/x"
  no "root cannot read that one" sudo -n cat "$work/x/a"
  git init -q -b main "$work/two"; echo two > "$work/two/a"; git -C "$work/two" add .; git -C "$work/two" commit -qm first
  ok "a second repository" git -C "$work/two" layerfs add "$work/y"; git config layerfs.allowOther true
  ok "gc of both" git layerfs gc --all; is "the first one is open" "$(sudo -n cat "$work/w/a")" one
  no "the second one is not" sudo -n cat "$work/y/a"; is "for its user it is" "$(cat "$work/y/a")" two
  ok "remove" git -C "$work/two" layerfs remove "$work/y"
  for w in w x; do ok "remove" git layerfs remove --force "$work/$w"; done
else
  no "add is refused" git layerfs add "$work/w"; is "with the reason" "$(grep -c user_allow_other "$work/log")" 1
fi
