#!/usr/bin/env bash
# A tour of afs: overlay mounts, copy-on-write, sharing, and snapshots.
#
# Usage: ./demo.sh
#
#   AFS_BIN=path           use this afs binary (default: cargo build --release)
#   AFS_DEMO_GCS=gs://b/p  also mount a GCS prefix at /data (needs credentials)
#   PAUSE=1                wait for Enter between steps
#   KEEP=1                 keep the demo directory afterwards
#
# Mounting NFS may need sudo; the script uses it only for mount/umount.

set -euo pipefail
export PAGER=cat GIT_PAGER=cat  # never stop in a pager

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEMO="$(mktemp -d "${TMPDIR:-/tmp}/afs-demo.XXXXXX")"
PORT=$((20000 + RANDOM % 20000))
SERVER_PID=""
MOUNTED=()

step() { printf '\n\033[1;36m%s\033[0m\n' "$*"; }
say()  { printf '\033[2m# %s\033[0m\n' "$*"; }
run()  { printf '\033[33m$\033[0m %s\n' "$*"; eval "$@"; }
# Like run, but for `afs snapshot create`: shows the id and returns it.
snap() { printf '\033[33m$\033[0m afs snapshot create -m "%s"\n' "$1" >&2; afs snapshot create -m "$1" | tee /dev/stderr; }
pause() { if [[ "${PAUSE:-}" == 1 ]]; then read -r -p "[Enter] " _; fi; }

mount_ws() {
    local mp="$DEMO/$1" cmd
    mkdir -p "$mp"
    if [[ "$(uname)" == Darwin ]]; then
        cmd=(mount_nfs -o "nolocks,vers=3,tcp,actimeo=1,port=$PORT,mountport=$PORT" 127.0.0.1:/ "$mp")
    else
        cmd=(mount -t nfs -o "vers=3,tcp,nolock,actimeo=1,port=$PORT,mountport=$PORT" 127.0.0.1:/ "$mp")
    fi
    "${cmd[@]}" 2>/dev/null || sudo "${cmd[@]}"
    MOUNTED+=("$mp")
}

unmount_all() {
    local mp
    for mp in ${MOUNTED[@]+"${MOUNTED[@]}"}; do
        umount "$mp" 2>/dev/null || umount -f "$mp" 2>/dev/null ||
            sudo umount "$mp" 2>/dev/null || sudo umount -f "$mp" 2>/dev/null || true
    done
    MOUNTED=()
}

start_server() {
    # Own process group: Ctrl-C must not kill the server before cleanup
    # unmounts, or the unmount hangs on a dead NFS server.
    set -m
    afs serve --listen "127.0.0.1:$PORT" "$@" >>serve.log 2>&1 &
    SERVER_PID=$!
    set +m
    for _ in $(seq 600); do
        (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null && return
        kill -0 "$SERVER_PID" 2>/dev/null || break
        sleep 0.1
    done
    echo "afs serve failed to start:" >&2
    cat serve.log >&2
    exit 1
}

stop_server() {
    unmount_all
    if [[ -n "$SERVER_PID" ]]; then
        kill -INT "$SERVER_PID" 2>/dev/null || true
        wait "$SERVER_PID" 2>/dev/null || true
        SERVER_PID=""
    fi
}

cleanup() {
    cd /
    stop_server
    if [[ "${KEEP:-}" == 1 ]]; then echo "kept $DEMO"; else rm -rf "$DEMO"; fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# Commits the files in $1 to a new repo on branch main.
make_repo() {
    git -C "$1" init -q -b main
    git -C "$1" add -A
    git -C "$1" -c user.name=demo -c user.email=demo@example.com commit -qm "Initial commit"
}

# ---------------------------------------------------------------------------
if [[ -n "${AFS_BIN:-}" ]]; then
    PATH="$(cd "$(dirname "$AFS_BIN")" && pwd):$PATH"
else
    (cd "$ROOT" && cargo build --release --quiet)
    PATH="$ROOT/target/release:$PATH"
fi
cd "$DEMO"

# Three small git repos stand in for real data sources.
mkdir -p sources/base/docs sources/app sources/reference
echo "Workspace base image" >sources/base/README.md
echo "Use small commits."   >sources/base/docs/guide.md
echo "old notes"            >sources/base/docs/obsolete.md
printf 'def greet():\n    return "hello"\n' >sources/app/app.py
echo "API reference v1"     >sources/reference/api.txt
for repo in base app reference; do make_repo "sources/$repo"; done

EXCLUDE="/reference"
[[ -n "${AFS_DEMO_GCS:-}" ]] && EXCLUDE+=", /data"
cat >afs.yaml <<EOF
mountpoint: workspace
host:
  state_dir: state

snapshots:
  exclude: [$EXCLUDE]

mounts:
  - path: /
    source: "git+file://$DEMO/sources/base#main"
  - path: /src/app
    source: "git+file://$DEMO/sources/app#main"
  - path: /reference
    source: "git+file://$DEMO/sources/reference#main"
    mode: ro
EOF
if [[ -n "${AFS_DEMO_GCS:-}" ]]; then
    printf '  - path: /data\n    source: "%s"\n    mode: ro\n' "$AFS_DEMO_GCS" >>afs.yaml
fi

# ---------------------------------------------------------------------------
step "1. A workspace built from three repos"
run "cat afs.yaml"
pause

step "2. Serve it over NFS and mount it"
start_server
mount_ws workspace
run "afs status"
run "find workspace -not -path '*/.git*' | sort"
if [[ -n "${AFS_DEMO_GCS:-}" ]]; then
    say "GCS is listed lazily; objects download on first read"
    run "ls workspace/data | head -5"
fi
pause

step "3. Edits are copy-on-write"
run "echo 'Edited by the agent' >> workspace/README.md"
run "cat workspace/README.md"
say "the source repo is untouched; the change lives in the upper layer"
run "cat sources/base/README.md"
run "cat state/upper/_root/README.md"
pause

step "4. Deletes become whiteouts"
run "rm workspace/docs/obsolete.md"
run "ls workspace/docs"
run "ls -a state/upper/_root/docs"
pause

step "5. Read-only mounts reject writes"
run "echo nope > workspace/reference/api.txt || true"
pause

step "6. Git works inside the workspace"
run "sed -i.bak 's/hello/hello from afs/' workspace/src/app/app.py && rm workspace/src/app/app.py.bak"
run "git -C workspace/src/app status --short"
run "git -C workspace/src/app diff --stat"
pause

step "7. A second client sees the same files"
mount_ws client2
run "echo 'from client 1' > workspace/shared.txt"
sleep 1.5  # attribute cache (actimeo=1)
run "echo 'from client 2' >> client2/shared.txt"
sleep 1.5
run "cat workspace/shared.txt"
pause

step "8. Snapshots are content-addressed"
SNAP1="$(snap "agent edits")"
run "echo 'more work' > workspace/later.txt"
snap "more work" >/dev/null
run "afs snapshot list"
say "both snapshots share unchanged files:"
run "find state/snapshots/blobs -type f | wc -l"
pause

step "9. Restore a snapshot to a plain directory"
run "afs snapshot restore $SNAP1 restored"
run "find restored -not -path '*/.git*' | sort"
pause

step "10. Boot a fresh workspace from a snapshot"
stop_server
start_server --from-snapshot "$SNAP1" --reset
mount_ws workspace
run "afs status"
run "cat workspace/README.md"
run "ls workspace"
say "later.txt is gone (it came after $SNAP1), and /reference is still live"
pause

step "Done"
