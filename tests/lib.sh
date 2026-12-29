# Shared by the test scripts: private folders and Git settings, and checks.
# shellcheck shell=bash
set -uo pipefail
bin=$(realpath "$1"); here=$(realpath "$(dirname "${BASH_SOURCE[0]}")/..")
work=$(realpath "$(mktemp -d "${TMPDIR:-/var/tmp}/git-layerfs-test.XXXXXX")")
macos=0; [ "$(uname)" = Darwin ] && macos=1
export GIT_CONFIG_GLOBAL="$work/gitconfig" GIT_CONFIG_NOSYSTEM=1 PATH="$here/target/debug:$PATH"
mkdir -p "$work/build/bundle/linux-$(uname -m)" "$work/bin" "$work/w t"
# The daemon runs from a folder of this test, so that it can be told from others.
if [ $macos = 1 ]; then cp "$bin/layerfs" "$bin/layerfs-daemon" "$work/bin/"; bin=$work/bin
else cp "$bin/layerfs-daemon" "$work/build/bundle/linux-$(uname -m)/"; fi
git config --global user.name test; git config --global user.email test@example.invalid
git config --global layerfs.program "$bin/layerfs"
[ $macos = 1 ] || git config --global layerfs.build "$work/build"; git config --global layerfs.root "$work/data"

# Whether this LayerFS keeps the uncommitted changes of a daemon that was killed.
keeps=${KEEPS:-0}
failures=0
daemons() { pgrep -u "$(id -u)" -f "^$work/(build/bundle/.*|bin)/layerfs-daemon"; }
# The folders of this test that are mounts, one in each line.
mounted() {
  if [ $macos = 1 ]; then /sbin/mount | sed -n 's/^[^ ]* on \(.*\) ([^(]*$/\1/p' | grep -F "$work/"
  else awk -v w="$work/" 'index($5, w) == 1 {print $5}' /proc/self/mountinfo | while read -r m; do printf '%b\n' "${m//\\0/\\00}"; done; fi
}
# These tools take other options on macOS.
size() { wc -c < "$1" | xargs; }
mtimes() { if [ $macos = 1 ]; then /usr/bin/stat -f '%N %Fm' "$@"; else stat -c '%n %.9Y' "$@"; fi; }
mounts() { mounted | wc -l | xargs; }
is_mounted() { [ "$(mounted | grep -cxF "$1")" = 1 ]; }
# As a user would, and by force.
unmount() { if [ $macos = 1 ]; then /sbin/umount "$1"; else fusermount3 -u "$1"; fi; }
detach() { if [ $macos = 1 ]; then /sbin/umount -f "$1"; else fusermount3 -uz "$1"; fi; }
detach_all() { mounted | while read -r m; do detach "$m"; done; }
finish() {
  detach_all
  for pid in $(daemons); do kill "$pid"; done
  if [ "$(mounts)" = 0 ] && [ "$failures" = 0 ]; then rm -rf "$work"; else echo "left for inspection: $work"; fi
  echo "$failures failed"; [ "$failures" = 0 ]
}
trap 'finish || exit 1' EXIT
ok() { local what=$1; shift; if "$@" >"$work/log" 2>&1; then echo "ok    $what"; else echo "FAIL  $what"; sed 's/^/      /' "$work/log"; failures=$((failures + 1)); fi; }
no() { local what=$1; shift; if "$@" >"$work/log" 2>&1; then echo "FAIL  $what (it was accepted)"; failures=$((failures + 1)); else echo "ok    $what"; fi; }
is() { if [ "$2" = "$3" ]; then echo "ok    $1"; else echo "FAIL  $1: want '$3', got '$2'"; failures=$((failures + 1)); fi; }
# macOS has no `timeout`.
within() { perl -e 'alarm shift; exec @ARGV or exit 127' "$@"; }
registered() { git worktree list --porcelain | grep -cxF "worktree $1"; }

kill_daemons() { for pid in $(daemons); do kill -9 "$pid"; done; sleep 0.4; }
# What a reboot leaves: no daemon and no mount.
reboot() {
  kill_daemons
  detach_all
}
# Overlays LayerFS keeps for a next mount.
kept() { find "$work/data/layerfs" -path '*/kept/*' -name '*.sqlite' | wc -l | xargs; }
git_dir() { git -C "$1" rev-parse --absolute-git-dir; }

# Stands in for `layerfs`. It kills its caller before or after the call that DIE names.
cat > "$work/killer" <<SH
#!/usr/bin/env bash
call="\$1 \$2"
[ "\${DIE:-}" = "before \$call" ] && { kill -9 \$PPID; exit 1; }
"$bin/layerfs" "\$@"; code=\$?
[ "\${DIE:-}" = "after \$call" ] && kill -9 \$PPID
exit \$code
SH
chmod +x "$work/killer"
dies() {
  local when=$1; shift
  ( export DIE="$when" GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=layerfs.program GIT_CONFIG_VALUE_0="$work/killer"; "$@" ) >"$work/log" 2>&1
  is "killed $when" $? 137
}
