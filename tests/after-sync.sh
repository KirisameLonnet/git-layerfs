#!/usr/bin/env bash
# What a worktree has when its daemon dies after a `sync`, `gc` or `warm`, or during one.
# usage: [KEEPS=1] tests/after-sync.sh <folder with layerfs and layerfs-daemon>
source "$(dirname "$0")/lib.sh"
repo="$work/repo"; git init -q -b main "$repo"; cd "$repo" || exit 2
echo target > .gitignore; echo one > a; echo one > b; git add . && git commit -qm first
w="$work/w"
begin() { rm -rf .git/layerfs/saved; git layerfs add "$w" -b "$1" 2>/dev/null; mkdir "$w/target"; echo built > "$w/target/x"; }
end() { ok "it can be removed" git layerfs remove --force "$w"; is "and leaves nothing in LayerFS" "$(kept)" 0; }
crash() { kill_daemons; ok "mount" git layerfs mount "$w"; }
status() { git -C "$w" status --porcelain | xargs; }
either() { [ "$keeps" = 1 ] && echo "$1" || echo "$2"; }
commits() { git -C "$w" commit -qam "$1"; }

echo "-- Git has committed since the sync"
begin s1; ok "sync" git layerfs sync "$w"; echo two > "$w/a"; commits second; crash
is "nothing looks reverted" "$(cat "$w/a") $(status)" "two "
is "the build output is there" "$(cat "$w/target/x")" built
echo three > "$w/a"; commits third; crash
is "nor after one more death" "$(cat "$w/a") $(status)" "three "; end

echo "-- only the files have changed since the sync"
begin s2; echo synced > "$w/a"; echo new > "$w/new"; ok "sync" git layerfs sync "$w"; echo later > "$w/a"; crash
is "the files" "$(cat "$w/a" "$w/new" | xargs)" "$(either "later new" "synced new")"
echo again > "$w/a"; ok "sync again" git layerfs sync "$w"; crash
is "the files" "$(cat "$w/a" "$w/new" | xargs)" "again new"; end

echo "-- uncommitted changes in the sync, and a Git commit since"
begin s3; echo precious > "$w/b"; echo new > "$w/new"; ok "sync" git layerfs sync "$w"; echo two > "$w/a"; git -C "$w" commit -qm second a; crash
is "the committed file is that of HEAD" "$(cat "$w/a")" two
is "the other one" "$(cat "$w/b")" "$(either precious one)"
if [ "$keeps" = 0 ]; then
  is "the change is set aside, and nothing else" "$(cd .git/layerfs/saved/* && grep -r . . | xargs)" "./b:precious"; is "the untracked file stays" "$(cat "$w/new")" new
fi
end

echo "-- Git has staged something since the sync"
begin s4; ok "sync" git layerfs sync "$w"; echo staged > "$w/a"; git -C "$w" add a; crash
is "the file and the index agree" "$(cat "$w/a") $(status)" "$(either "staged M a" "one ")"; end

echo "-- files Git has got and lost since the worktree was made"
begin s6; echo f > "$w/f"; git -C "$w" add f; commits f
ok "sync" git layerfs sync "$w"; git -C "$w" rm -q f; git -C "$w" mv b c; commits gone; crash
is "deleted and renamed files stay away" "$(cd "$w" && echo [a-f]) $(git -C "$w" status --porcelain -uno)" "a c "; end
begin s7; echo one > "$w/target/kept"; git -C "$w" add -f target/kept; commits kept; echo edited > "$w/target/kept"; ok "sync" git layerfs sync "$w"
echo two > "$w/a"; git -C "$w" commit -qm second a; crash
is "a tracked file that is ignored" "$(cat "$w/target/kept")" "$(either edited one)"
[ "$keeps" = 0 ] && is "its change is set aside" "$(cat .git/layerfs/saved/*/target/kept)" edited; end
begin s8; echo old > "$w/n"; mkdir "$w/d"; echo old > "$w/d/x"; ok "sync" git layerfs sync "$w"; echo new > "$w/n"; rm -r "$w/d"; echo file > "$w/d"; git -C "$w" add n d; commits n; crash
is "files Git did not have then" "$(cat "$w/n" "$w/d" | xargs) $(status)" "new file "
[ "$keeps" = 0 ] && is "are set aside" "$(cat .git/layerfs/saved/*/n .git/layerfs/saved/*/d/x | xargs)" "old old"; end

echo "-- changes Git was told not to look at"
for mark in skip-worktree assume-unchanged; do for how in sync gc; do
  begin "m$mark$how"; git -C "$w" update-index --$mark b; echo local > "$w/b"; 
  # LayerFS 2.0.1 refuses to compact here, after the worktree is mounted again.
  [ $how = gc ] && git layerfs gc 2>/dev/null; ok "sync" git layerfs sync "$w"; crash
  is "a change under $mark stays" "$(cat "$w/b") $(status)" "local "
  git -C "$w" update-index --no-$mark b; git -C "$w" stash -q; echo other > "$w/b"; commits other; git -C "$w" stash drop -q; crash
  is "HEAD's file" "$(cat "$w/b") $(status)" "other "
  [ "$keeps" = 0 ] && is "and the change is set aside" "$(cat .git/layerfs/saved/*/b)" local; end
done; done

echo "-- an index in two files"
begin x1; git config core.splitIndex true; git config splitIndex.sharedIndexExpire now
git -C "$w" update-index --split-index; echo mine > "$w/b"; ok "sync" git layerfs sync "$w"
for i in 1 2 3; do echo $i > "$w/a"; git -C "$w" add a; git -C "$w" update-index --split-index; git -C "$w" commit -qm $i; done; crash
is "HEAD's file" "$(cat "$w/a")" 3
if [ "$keeps" = 0 ]; then is "the change is set aside" "$(cat .git/layerfs/saved/*/b)" mine; else is "the change stays" "$(cat "$w/b")" mine; fi
git config --unset core.splitIndex; git config --unset splitIndex.sharedIndexExpire; end

echo "-- a folder became a link"
begin l1; mkdir "$w/d" "$w/real"; echo x > "$w/d/x"; echo y > "$w/d/y"; git -C "$w" add d; commits d; rm -r "$w/d"; ln -s real "$w/d"; ok "sync" git layerfs sync "$w"; echo two > "$w/a"; git -C "$w" commit -qm second a; crash
if [ "$keeps" = 0 ]; then
  is "HEAD's folder is back" "$(cat "$w/d/x" "$w/d/y" | xargs) $(status)" "x y "; is "the link is set aside" "$(readlink .git/layerfs/saved/*/d)" real
fi
end

echo "-- Git is killed while a mount uses it"
begin l2; g=$(git_dir "$w"); ok "sync" git layerfs sync "$w"; echo two > "$w/a"; commits second; kill_daemons
mkdir -p "$work/shim"; printf '#!/bin/sh\ncase "$*" in *read-tree*) touch "%s/index.lock"; kill -9 $$;; esac\nexec %s "$@"\n' "$g" "$(command -v git)" > "$work/shim/git"; chmod +x "$work/shim/git"
if [ "$keeps" = 0 ]; then no "mount fails" env PATH="$work/shim:$PATH" git-layerfs mount "$w"; fi
ok "the next one works" git layerfs mount "$w"; is "nothing looks reverted" "$(cat "$w/a") $(status)" "two "; ok "Git is not locked" git -C "$w" add a; end

echo "-- a sync after the mount was detached by hand"
begin l3; ok "sync" git layerfs sync "$w"; echo mine > "$w/b"; sync "$w/b"; fusermount3 -u "$w"; no "mount is refused while the daemon runs" git layerfs mount "$w"; crash
ok "sync" git layerfs sync "$w"; crash; is "it has the change" "$(cat "$w/b") $(cat "$w/target/x")" "mine built"; end

echo "-- things Git does not add"
begin s9; git init -q "$w/empty"; ok "sync" git layerfs sync "$w"; echo two > "$w/a"; commits second; crash
is "an empty repository stays" "$(cat "$w/a") $([ -d "$w/empty/.git" ] && echo there)" "two there"; end
begin s10; echo x > "$w/ü"; git -C "$w" add .; commits name; git config core.quotePath false
ok "sync with a name that is not ASCII" git layerfs sync "$w"; echo two > "$w/ü"; commits second; crash; is "nothing looks reverted" "$(cat "$w/ü") $(status)" "two "; git config --unset core.quotePath; end

echo "-- a sparse checkout"
begin s11; git -C "$w" sparse-checkout set --no-cone /a; ok "sync" git layerfs sync "$w"; git -C "$w" sparse-checkout disable; crash
is "files that are no longer left out are there" "$(cat "$w/b") $(git -C "$w" status --porcelain)" "one "; end

echo "-- a branch without commits"
begin s12; ok "sync" git layerfs sync "$w"; git -C "$w" checkout -q --orphan fresh; echo two > "$w/a"; git -C "$w" add a; crash
is "what is staged is there" "$(cat "$w/a" "$w/b" | xargs)" "two one"; end

echo "-- the repository moves after a sync"
begin s13; ok "sync" git layerfs sync "$w"; mv "$repo" "$repo.new"; cd "$repo.new" || exit 2; git worktree repair >/dev/null 2>&1; ok "mount" git layerfs mount "$w"; crash
is "Git works in it" "$(cat "$w/a") $(status)" "one "; crash; is "also later" "$(cat "$w/a") $(status)" "one "
mv "$repo.new" "$repo"; cd "$repo" || exit 2; git worktree repair >/dev/null 2>&1; git layerfs mount "$w"; end

echo "-- a mount is killed after a sync"
begin s14; ok "sync" git layerfs sync "$w"; echo two > "$w/a"; commits second; kill_daemons; dies "after workspace mount" git layerfs mount "$w"
[ "$keeps" = 0 ] && no "old files cannot be committed" git -C "$w" commit -qam bad
no "sync does not take them for the latest" git layerfs sync --all
ok "mount" git layerfs mount "$w"; is "nothing looks reverted" "$(cat "$w/a") $(status)" "two "; echo x > "$w/a"; ok "Git is not locked" git -C "$w" commit -qam x; end
begin s15; echo mine > "$w/a"; dies "after workspace mount" git layerfs gc; no "nothing is committed until it is mounted" git -C "$w" commit -qam bad
ok "mount" git layerfs mount "$w"; is "the files" "$(cat "$w/a")" mine; commits mine; echo two > "$w/a"; commits second; crash; is "nothing looks reverted" "$(cat "$w/a") $(status)" "two "; end

echo "-- a sync without changes"
begin s5; ok "sync" git layerfs sync "$w"
head_of() { LAYERFS_ROOT="$work/data/layerfs" LAYERFS_BUILD="$work/build" LAYERFS_CALLER=test "$bin/layerfs" workspace status "host:$(sed -n 's/.*"branch": "\(.*\)".*/\1/p' "$(git_dir "$w")/layerfs.json")" --detail --json | grep -o '"branch_head":"[^"]*"'; }
before=$(head_of); ok "sync again" git layerfs sync "$w"; is "it makes no LayerFS commit" "$(head_of)" "$before"
echo two > "$w/a"; ok "sync" git layerfs sync "$w"; commits second; ok "sync after a Git commit of the same files" git layerfs sync "$w"
echo later > "$w/target/x"; crash; is "the files" "$(cat "$w/a" "$w/target/x" | xargs) $(status)" "$(either "two later " "two built ")"; end

echo "-- a sync is killed"
for when in "before workspace commit" "after workspace commit"; do
  begin "k${when%% *}"; echo old > "$w/b"; git layerfs sync "$w"; echo new > "$w/b"; dies "$when" git layerfs sync "$w"
  echo two > "$w/a"; git -C "$w" commit -qm second a; crash
  is "nothing looks reverted" "$(cat "$w/a") $(git -C "$w" status --porcelain a)" "two "
  [ "$keeps" = 0 ] && is "only the change is set aside" "$(cd .git/layerfs/saved/* && grep -r . . | xargs)" "./b:$([ "$when" = "after workspace commit" ] && echo new || echo old)"
  end
done

echo "-- a gc is killed"
steps=("before workspace commit" "after workspace commit" "after workspace unmount" "after store compact")
# Only a LayerFS with shallow forks gives a worktree a new Branch here.
[ "$keeps" = 1 ] && steps+=("after branch fork" "after branch remove")
for when in "${steps[@]}"; do
  begin "g${when//[^a-z]/}"; echo mine > "$w/a"; echo new > "$w/new"; dies "$when" git layerfs gc
  ok "mount" git layerfs mount "$w"; is "the files" "$(cat "$w/a" "$w/new" "$w/target/x" | xargs)" "mine new built"
  # Before its commit nothing but the daemon has the untracked file.
  want="?? new"; [ "$when$keeps" = "before workspace commit0" ] && want=""
  commits "of $when"; echo more > "$w/a"; commits "more of $when"; crash
  is "nothing looks reverted" "$(cat "$w/a") $(status)" "more $want"; end
done

echo "-- a gc right after a worktree was removed"
begin g0
if [ "$keeps" = 1 ]; then ok "gc" git layerfs gc; else no "gc says that it could not compact" git layerfs gc; is "and why" "$(grep -c 'for a minute' "$work/log")" 1; fi
is "the files are there" "$(cat "$w/target/x")" built; end

echo "-- after a gc"
# In a Store of its own: LayerFS keeps the other one open for a minute.
git init -q -b main "$work/repo2"; cd "$work/repo2" || exit 2
echo target > .gitignore; echo one > a; git add . && git commit -qm first; repo="$work/repo2"
begin g1; ok "gc" git layerfs gc; ok "a second gc" git layerfs gc; echo mine > "$w/a"; ok "gc" git layerfs gc; is "the files" "$(cat "$w/a" "$w/target/x" | xargs)" "mine built"
commits second; echo two > "$w/a"; commits third; crash; is "nothing looks reverted" "$(cat "$w/a") $(status)" "two "
cd "$w" || exit 2; no "gc says that a worktree is in use" git layerfs gc; cd "$repo" || exit 2; is "which stays" "$(cat "$w/a")" two
reboot; no "sync says that it is not mounted" git layerfs sync "$w"
mv "$w" "$w.away"; ok "prune" git layerfs prune; is "it keeps files that only LayerFS has" "$(registered "$w")" 1; mv "$w.away" "$w"
ok "mount" git layerfs mount "$w"; is "the build output is there" "$(cat "$w/target/x")" built; end

echo "-- warm"
begin w1; git init -q "$w/nested"; echo n > "$w/nested/n"
for when in "after branch fork" "after workspace mount" "after workspace commit" "after workspace unmount"; do
  dies "$when" git layerfs warm "$w"; ok "prune cleans up" git layerfs prune
  is "nothing is left" "$(find .git/layerfs -name 'warm*' | wc -l) $(mounts)" "0 1"
done
ok "warm" git layerfs warm "$w"; ok "add" git layerfs add "$work/n" -b w2
is "it has the build output and is clean" "$(cat "$work/n/target/x") $(git -C "$work/n" status --porcelain)" "built "
ok "remove" git layerfs remove "$work/n"
git init -q -b main "$work/sub"; echo s > "$work/sub/s"; git -C "$work/sub" add .; git -C "$work/sub" commit -qm sub
git config --global protocol.file.allow always; git -C "$w" submodule --quiet add "$work/sub" sub; git -C "$w" commit -qm sub
ok "warm with a submodule" git layerfs warm "$w"; ok "add" git layerfs add "$work/m" -b w3 w1; is "the submodule is not shared" "$(ls -A "$work/m/sub")$(git -C "$work/m" status --porcelain)" ""; ok "remove" git layerfs remove "$work/m"
is "no LayerFS Branch is left to remove" "$(ls .git/layerfs/removed)" ""
git -C "$w" sparse-checkout set --no-cone /a; no "warm refuses a sparse checkout" git layerfs warm "$w"; end
