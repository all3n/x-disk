#!/bin/sh
# Runs the protocol probe of `scripts/nfs-probe.py` against the NFSv3 gateway that
# `x-disk mount --via nfs` starts for its own mount. macOS only; no sudo needed.
#
#   scripts/nfs-probe.sh [path-to-x-disk]        (default: ./target/debug/x-disk)
#
# A throwaway drive is mounted over a temporary directory and everything is taken down again;
# nothing of a real setup is touched. The mount is unmounted while the mounter still runs.
set -u

BIN=${1:-./target/debug/x-disk}
WORK=$(mktemp -d /tmp/x-disk-nfs-probe.XXXXXX) || exit 2
WORK=$(cd "$WORK" && pwd -P)
SITE=$WORK/site
MNT=$WORK/mnt
FAILED=0

cleanup() {
    cd /
    if mount | grep -q " on $MNT "; then
        /sbin/umount -f "$MNT" 2>/dev/null
    fi
    if [ -f "$WORK/mounter.pid" ]; then
        kill "$(cat "$WORK/mounter.pid")" 2>/dev/null
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 1' INT TERM

[ -x "$BIN" ] || {
    echo "no executable at $BIN; build it or pass the path" >&2
    exit 2
}

mkdir -p "$SITE" "$MNT"
printf 'probe content\n' > "$SITE/a.txt"

env -i HOME="$HOME" PATH="$PATH" RUST_LOG=info \
    "$BIN" mount "$MNT" --no-db --via nfs --mount "/site=$SITE" \
    > "$WORK/mount.log" 2>&1 &
echo $! > "$WORK/mounter.pid"

# The mount has to come up, and the gateway's port is what the mount ended up on.
i=0
while [ $i -lt 60 ]; do
    grep -q "the drives are mounted" "$WORK/mount.log" 2>/dev/null && break
    /bin/sleep 0.5
    i=$((i + 1))
done
if ! mount | grep -q " on $MNT "; then
    sed 's/\x1b\[[0-9;]*m//g' "$WORK/mount.log" >&2
    echo "the mount did not come up" >&2
    exit 2
fi
PORT=$(lsof -nP -iTCP -sTCP:LISTEN -a -p "$(cat "$WORK/mounter.pid")" 2>/dev/null |
    awk '/127\.0\.0\.1:/ {gsub(".*:", "", $9); print $9; exit}')
if [ -z "${PORT:-}" ]; then
    echo "the gateway's port was not found" >&2
    exit 2
fi

if python3 "$(cd "$(dirname "$0")" && pwd)/nfs-probe.py" 127.0.0.1 "$PORT" "/x-disk" "$SITE/a.txt"; then
    echo "ok    the NFS protocol probe"
else
    echo "FAIL  the NFS protocol probe"
    FAILED=1
fi

# Unmount while the mounter still runs: it notices and stops on its own.
/sbin/umount "$MNT" 2>/dev/null
i=0
while [ $i -lt 40 ]; do
    state=$(ps -o stat= -p "$(cat "$WORK/mounter.pid")" 2>/dev/null) || state=
    [ -z "$state" ] && break
    /bin/sleep 0.25
    i=$((i + 1))
done
[ -z "$state" ] && echo "ok    the mounter left on its own" || {
    echo "FAIL  the mounter stayed after the unmount"
    FAILED=1
}

[ "$FAILED" -eq 0 ]
