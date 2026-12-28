#!/usr/bin/env bash
# Several repositories in one Store that the user made: a SQLite one, or the PostgreSQL database
# of PG_URL (as postgresql://127.0.0.1:5432/db?sslmode=disable), PG_USER and PG_PASSWORD.
# usage: [KEEPS=1] [PG_URL=…] tests/shared-store.sh <folder with layerfs and layerfs-daemon>
source "$(dirname "$0")/lib.sh"
cd "$work" || exit 2

echo "-- any call of layerfs"
if [ -n "${PG_URL:-}" ]; then
  connect() { printf %s "$PG_PASSWORD" | git layerfs fs store connect team "$PG_URL" --user "$PG_USER" --password-stdin; }
  ok "connect a PostgreSQL Store" connect
else ok "create a Store" git layerfs fs store create team; fi
is "it is listed" "$(git layerfs fs store list --json | grep -c '"team"')" 1
git layerfs fs store get nothing >"$work/log" 2>&1; is "the exit code is that of layerfs" $? 125
mkdir folder; echo hi > folder/f; ok "import a folder" git layerfs fs project init team/mine "$work/folder"
ok "fork" git layerfs fs branch fork team/mine work
is "its input and output" "$(echo hello | git layerfs fs file write team/mine work /g -m x >/dev/null; git layerfs fs file read team/mine work /g --json | grep -c hello)" 1

echo "-- two repositories in one Store"
git config --global layerfs.store team
for r in r1 r2; do
  git init -q -b main $r; echo target > $r/.gitignore; echo $r > $r/a; git -C $r add .; git -C $r commit -qm first
  ok "add in $r" git -C $r layerfs add "$work/w$r" -b feature; mkdir "w$r/target"; echo built-$r > "w$r/target/x"
  is "its files" "$(cat "w$r/a")" $r
done
is "both are in the Store" "$(git layerfs fs project list --store team --json | grep -oE '"team/r-[^"]*"' | sort -u | wc -l | xargs)" 2
is "neither has one of its own" "$(git layerfs fs store list --json | grep -oE '"engine"' | wc -l | xargs)" 1
ok "warm" git -C r1 layerfs warm "$work/wr1"; ok "add" git -C r1 layerfs add "$work/wr1b" -b b
is "a new worktree has the build output" "$(cat wr1b/target/x)" built-r1
ok "remove" git -C r1 layerfs remove --force "$work/wr1b"
ok "sync" git -C r1 layerfs sync "$work/wr1"

echo "-- the setting changes"
git config --global --unset layerfs.store
ok "a repository keeps its Store" git -C r1 layerfs add "$work/wr1c" -b c; is "the build output" "$(cat wr1c/target/x)" built-r1

echo "-- the daemon dies"
kill_daemons; ok "mount" git layerfs mount --all
is "the files" "$(cat wr1/a wr1/target/x wr2/a | xargs)" "r1 built-r1 r2"

echo "-- gc"
within() { perl -e 'alarm shift; exec @ARGV' "$@"; }
git init -q z; mkdir z/.git/layerfs; : > z/.git/layerfs/store.json
sed -i.old "s#^\\[#[ \"$work/z/.git\",#" data/repositories.json; is "a damaged repository is on the list" "$(grep -c '/z/.git' data/repositories.json)" 1
ok "remove" git -C r1 layerfs remove --force "$work/wr1c"
( cd "$work/wr2" && exec sleep 30 ) & sleeper=$!; sleep 0.2
no "refused while a program is in the other repository's worktree" git -C r1 layerfs gc
kill $sleeper; wait $sleeper 2>/dev/null
is "everything is mounted" "$(cat wr1/target/x wr2/a | xargs)" "built-r1 r2"
gc_works() { for _ in $(seq 16); do "$@" && return; sleep 5; done; return 1; }
ok "after a minute without calls it works" gc_works git -C r1 layerfs gc
is "everything is mounted" "$(cat wr1/target/x wr2/a | xargs)" "built-r1 r2"
mv r1 r3; git -C r3 worktree repair >/dev/null 2>&1; ok "add after the repository moved" git -C r3 layerfs add "$work/wr3" -b moved; ln -s r3 r1
is "it is on the list twice" "$(grep -cE '/r[13]/.git' data/repositories.json)" 2
ok "gc of a repository with two paths ends" gc_works within 60 git -C r3 layerfs gc; is "everything is mounted" "$(cat wr3/a wr1/target/x wr2/a | xargs)" "r1 built-r1 r2"
ok "remove" git -C r3 layerfs remove --force "$work/wr3"
ok "the worktrees from before the move are known" git -C r1 layerfs sync "$work/wr1"
for r in r1 r2; do ok "remove in $r" git -C $r layerfs remove --force "$work/w$r"; done
