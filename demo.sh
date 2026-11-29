#!/usr/bin/env bash
# Walks through afs features end to end:
#   overlay mounts (git, read-only, optional GCS), copy-on-write,
#   whiteouts, git working through the overlay, two clients sharing one
#   workspace read-write, snapshots, restore, and booting from a snapshot.
#
# Usage: ./demo.sh
#
# Environment:
#   AFS_BIN=path            use an existing afs binary (default: cargo build --release)
#   AFS_DEMO_GIT=url        clone this repo instead of a generated local one
#   AFS_DEMO_GCS=gs://b/p   also mount a GCS prefix at /data (needs ADC credentials)
#   PAUSE=1                 wait for Enter between steps
#   KEEP=1                  keep the demo directory afterwards
#
# Mounting NFS needs privileges on most systems; the script falls back to sudo
# for mount/umount only. Linux needs the NFS client (nfs-common / nfs-utils).

set -euo pipefail

# Never stop for a pager (e.g. `git diff`) in the middle of the demo.
export PAGER=cat GIT_PAGER=cat

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DEMO="$(mktemp -d "${TMPDIR:-/tmp}/afs-demo.XXXXXX")"
PORT=$((20000 + RANDOM % 20000))
SERVER_PID=""
MOUNTED=()

bold() { printf '\n\033[1;36m==> %s\033[0m\n' "$*"; }
note() { printf '\033[2m    %s\033[0m\n' "$*"; }
run() { printf '\033[33m$ %s\033[0m\n' "$*"; eval "$@"; }
pause() { [[ "${PAUSE:-}" == 1 ]] && { read -r -p "    [Enter] " _; } || true; }

mount_nfs_at() {
    local mp=$1
    mkdir -p "$mp"
    local cmd
    if [[ "$(uname)" == Darwin ]]; then
        cmd=(mount_nfs -o "nolocks,vers=3,tcp,actimeo=1,port=$PORT,mountport=$PORT" "127.0.0.1:/" "$mp")
    else
        cmd=(mount -t nfs -o "vers=3,tcp,nolock,actimeo=1,port=$PORT,mountport=$PORT" "127.0.0.1:/" "$mp")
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
    # Run the server in its own process group so Ctrl-C reaches only the
    # script: cleanup must unmount while the server is still alive, or the
    # unmount hangs on a dead NFS server.
    set -m
    "$AFS" -c "$DEMO/afs.yaml" serve --listen "127.0.0.1:$PORT" "$@" >>"$DEMO/serve.log" 2>&1 &
    SERVER_PID=$!
    set +m
    for _ in $(seq 1 600); do
        if (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null; then
            return
        fi
        if ! kill -0 "$SERVER_PID" 2>/dev/null; then
            echo "afs serve exited; log:" >&2
            cat "$DEMO/serve.log" >&2
            exit 1
        fi
        sleep 0.1
    done
    echo "afs serve did not start listening; log:" >&2
    cat "$DEMO/serve.log" >&2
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
    if [[ "${KEEP:-}" == 1 ]]; then
        echo "demo files kept in $DEMO"
    else
        rm -rf "$DEMO"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# ---------------------------------------------------------------------------
bold "Building afs"
if [[ -n "${AFS_BIN:-}" ]]; then
    AFS="$AFS_BIN"
else
    (cd "$ROOT" && cargo build --release --quiet)
    AFS="$ROOT/target/release/afs"
fi
note "binary: $AFS"
note "demo dir: $DEMO"

# ---------------------------------------------------------------------------
bold "Creating data sources"
# Commits the files already in $1 to a new repo on branch main.
make_repo() {
    git -C "$1" init -q -b main
    git -C "$1" add -A
    git -C "$1" -c user.name=demo -c user.email=demo@example.com commit -qm "Initial commit"
}

mkdir -p "$DEMO/base/docs" "$DEMO/reference"
echo "Workspace base image" >"$DEMO/base/README.md"
echo "Use small commits."   >"$DEMO/base/docs/guide.md"
echo "old notes"            >"$DEMO/base/docs/obsolete.md"
echo "API reference v1"     >"$DEMO/reference/api.txt"
make_repo "$DEMO/base"
make_repo "$DEMO/reference"

if [[ -n "${AFS_DEMO_GIT:-}" ]]; then
    GIT_SRC="git+$AFS_DEMO_GIT"
else
    REPO="$DEMO/repo"
    mkdir -p "$REPO"
    git -C "$REPO" init -q -b main
    printf 'def greet():\n    return "hello"\n' >"$REPO/app.py"
    make_repo "$REPO"
    GIT_SRC="git+file://$REPO#main"
fi
note "root:        git+file://$DEMO/base#main"
note "read-only:   git+file://$DEMO/reference#main"
note "git:         $GIT_SRC"

EXCLUDE='"/reference"'
[[ -n "${AFS_DEMO_GCS:-}" ]] && EXCLUDE+=', "/data"'

cat >"$DEMO/afs.yaml" <<EOF
mountpoint: "$DEMO/workspace"
state_dir: "$DEMO/state"

cache:
  dir: "$DEMO/cache"

snapshots:
  store: "$DEMO/snapshots"
  exclude: [$EXCLUDE]

mounts:
  - path: /
    source: "git+file://$DEMO/base#main"
  - path: /src/app
    source: "$GIT_SRC"
  - path: /reference
    source: "git+file://$DEMO/reference#main"
    mode: ro
EOF

if [[ -n "${AFS_DEMO_GCS:-}" ]]; then
    cat >>"$DEMO/afs.yaml" <<EOF
  - path: /data
    source: "$AFS_DEMO_GCS"
    mode: ro
EOF
    note "gcs:         $AFS_DEMO_GCS"
fi
run "cat $DEMO/afs.yaml"
pause

# ---------------------------------------------------------------------------
bold "Serving the workspace over NFS and mounting it"
start_server
WS="$DEMO/workspace"
mount_nfs_at "$WS"
run "'$AFS' -c '$DEMO/afs.yaml' status"
run "find '$WS' -not -path '*/.git*' | sed 's|$WS|/workspace|' | sort"
if [[ -n "${AFS_DEMO_GCS:-}" ]]; then
    note "GCS objects are listed lazily; contents download on first read:"
    run "ls '$WS/data' | head"
fi
pause

# ---------------------------------------------------------------------------
bold "Copy-on-write: edits never touch the sources"
run "echo 'Edited by the agent' >> '$WS/README.md'"
run "cat '$WS/README.md'"
note "the source is unchanged:"
run "cat '$DEMO/base/README.md'"
note "the change lives in the workspace's upper layer:"
run "cat '$DEMO/state/upper/_root/README.md'"
pause

bold "Deletes are recorded as whiteouts"
run "rm '$WS/docs/obsolete.md'"
run "ls '$WS/docs'"
note "source still has it:"
run "ls '$DEMO/base/docs'"
note "upper layer holds a whiteout marker:"
run "ls -a '$DEMO/state/upper/_root/docs'"
pause

bold "Read-only mounts reject writes"
run "cat '$WS/reference/api.txt'"
run "echo nope > '$WS/reference/api.txt' 2>&1 || echo '(write rejected: read-only file system)'"
pause

# ---------------------------------------------------------------------------
bold "Git works inside the overlay; the shared clone stays pristine"
run "cd '$WS/src/app' && git log --oneline | head -3"
run "cd '$WS/src/app' && sed -i.bak 's/hello/hello from afs/' app.py && rm -f app.py.bak"
run "cd '$WS/src/app' && git status --short && git diff --stat"
note "the cached clone (shared by all workspaces) is unchanged:"
run "grep -H return '$DEMO/cache/git/'*/app.py"
cd "$DEMO"
pause

# ---------------------------------------------------------------------------
bold "Sharing: a second client mounts the same workspace read-write"
WS2="$DEMO/workspace-client2"
mount_nfs_at "$WS2"
run "echo 'written by client 1' > '$WS/shared.txt'"
sleep 1.5  # attribute cache (actimeo=1)
run "cat '$WS2/shared.txt'"
run "echo 'reply from client 2' >> '$WS2/shared.txt'"
sleep 1.5
run "cat '$WS/shared.txt'"
note "Use 'listen = \"0.0.0.0:11111\"' to let other hosts mount it too."
pause

# ---------------------------------------------------------------------------
bold "Snapshots: content-addressed and deduplicated"
SNAP1="$("$AFS" -c "$DEMO/afs.yaml" snapshot create -m "after agent edits")"
note "snapshot id: $SNAP1"
run "echo 'more work' > '$WS/later.txt'"
SNAP2="$("$AFS" -c "$DEMO/afs.yaml" snapshot create -m "more work")"
note "snapshot id: $SNAP2"
run "'$AFS' -c '$DEMO/afs.yaml' snapshot list"
note "unchanged files are stored once across both snapshots:"
run "find '$DEMO/snapshots/blobs' -type f | wc -l | tr -d ' '"
note "/reference is in snapshots.exclude, so it is not captured."
pause

bold "Restoring a snapshot into a plain directory"
run "'$AFS' -c '$DEMO/afs.yaml' snapshot restore '$SNAP1' '$DEMO/restored'"
run "find '$DEMO/restored' -not -path '*/.git/*' -not -name .git | sed 's|$DEMO/restored|restored|' | sort"
run "cat '$DEMO/restored/shared.txt'"
run "test -e '$DEMO/restored/later.txt' && echo 'later.txt present' || echo 'later.txt absent (created after $SNAP1)'"
pause

# ---------------------------------------------------------------------------
bold "Booting a fresh workspace from a snapshot"
stop_server
note "--from-snapshot serves the snapshot as the root; --reset discards local changes."
start_server --from-snapshot "$SNAP1" --reset
mount_nfs_at "$WS"
run "'$AFS' -c '$DEMO/afs.yaml' status"
run "cat '$WS/README.md'"
run "grep return '$WS/src/app/app.py'"
run "ls '$WS/docs'"
note "mounts excluded from snapshots stay live:"
run "cat '$WS/reference/api.txt'"
note "and the restored workspace is writable again:"
run "echo 'continuing from $SNAP1' > '$WS/resume.txt' && cat '$WS/resume.txt'"
pause

bold "Done"
note "server log: $DEMO/serve.log"
