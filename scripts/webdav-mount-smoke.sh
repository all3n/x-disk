#!/bin/sh
# Mounts a throwaway x-disk gateway with the WebDAV client macOS ships, reads and writes
# through the mount, and takes everything down again. macOS only; no sudo needed.
#
#   scripts/webdav-mount-smoke.sh [path-to-x-disk]        (default: ./target/debug/x-disk)
#
# The gateway runs without a database, over a temporary directory, on 127.0.0.1:${PORT:-18090},
# so nothing of a real setup is touched. The mount is taken down before the gateway is stopped:
# a mount whose server is gone cannot be unmounted.
set -u

BIN=${1:-./target/debug/x-disk}
PORT=${PORT:-18090}
BASE=http://127.0.0.1:$PORT
WORK=$(mktemp -d /tmp/x-disk-dav-smoke.XXXXXX) || exit 2
# The mount table and `umount` name the directory by its real path.
WORK=$(cd "$WORK" && pwd -P)
SITE=$WORK/site
MNT=$WORK/mnt
SERVER=
FAILED=0
CHECKED=0

cleanup() {
    # Nothing may be standing in the mount when it goes.
    cd /
    /sbin/umount "$MNT" 2>/dev/null
    if [ -n "$SERVER" ]; then
        kill "$SERVER" 2>/dev/null
        wait "$SERVER" 2>/dev/null
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 1' INT TERM

now() {
    perl -MTime::HiRes=time -e 'printf "%.3f", time'
}

# `until_true "command"`: up to five seconds for `command` to hold.
until_true() {
    i=0
    while [ $i -lt 100 ]; do
        if (eval "$1") 2>/dev/null; then
            return 0
        fi
        sleep 0.05
        i=$((i + 1))
    done
    return 1
}

hash() {
    /usr/bin/shasum -a 256 "$1" 2>/dev/null | cut -d' ' -f1
}

# `check "what" "command"`: the command has to hold.
check() {
    CHECKED=$((CHECKED + 1))
    if (eval "$2") 2>/dev/null; then
        echo "ok    $1"
    else
        echo "FAIL  $1"
        FAILED=$((FAILED + 1))
    fi
}

# `settles "what" "command"`: the command has to come to hold within five seconds, as the
# client uploads after the application has closed the file.
settles() {
    CHECKED=$((CHECKED + 1))
    if until_true "$2"; then
        echo "ok    $1"
    else
        echo "FAIL  $1"
        FAILED=$((FAILED + 1))
    fi
}

[ -x "$BIN" ] || {
    echo "no executable at $BIN; build it or pass the path" >&2
    exit 2
}
if lsof -nP -iTCP:"$PORT" -sTCP:LISTEN 2>/dev/null | grep -q .; then
    echo "something already listens on port $PORT; set PORT to a free one" >&2
    exit 2
fi
mkdir -p "$SITE" "$MNT"

# What the mount starts out with.
printf 'hello from x-disk\n' > "$SITE/hello.txt"
mkdir -p "$SITE/中文 目录"
printf 'unicode dir file\n' > "$SITE/中文 目录/文件.txt"
head -c 268435456 /dev/urandom > "$SITE/big.bin"
head -c 33554432 /dev/urandom > "$WORK/piece.bin"

# A gateway of its own, without a database and without a token.
env -u X_DISK_API_TOKEN -u X_DISK_MASTER_KEY -u X_DISK_DATABASE_URL -u X_DISK_CACHE_DIR \
    -u X_DISK_WEB_DIR "$BIN" serve --no-db --mount "/site=$SITE" --bind "127.0.0.1:$PORT" \
    >"$WORK/gateway.log" 2>&1 &
SERVER=$!
until_true "curl -s -o /dev/null -m 1 $BASE/api/v1/health" || {
    echo "the gateway did not come up on $BASE" >&2
    cat "$WORK/gateway.log" >&2
    exit 2
}

if ! /sbin/mount_webdav "http://localhost:$PORT/dav/site" "$MNT"; then
    echo "mount_webdav failed" >&2
    exit 2
fi
cd "$MNT" || exit 2

echo "through the mount at $MNT:"
check "the root is listed" '[ "$(ls | tr "\n" " ")" = "big.bin hello.txt 中文 目录 " ]'
check "a small file reads" '[ "$(cat hello.txt)" = "hello from x-disk" ]'
check "a file in a directory with a Chinese name reads" \
    '[ "$(cat "中文 目录/文件.txt")" = "unicode dir file" ]'

echo written-via-mount > written.txt
settles "a written file reaches the drive" \
    '[ "$(cat '"$SITE"'/written.txt 2>/dev/null)" = "written-via-mount" ]'
check "a written file reads back" '[ "$(cat written.txt)" = "written-via-mount" ]'
printf 'line two\n' >> written.txt
settles "an append reaches the drive" \
    '[ "$(cat '"$SITE"'/written.txt 2>/dev/null | tr "\n" "|")" = "written-via-mount|line two|" ]'

mkdir dir
cp hello.txt dir/copy.txt
settles "a copy inside the mount reaches the drive" \
    '[ "$(cat '"$SITE"'/dir/copy.txt 2>/dev/null)" = "hello from x-disk" ]'
mv dir/copy.txt dir/renamed.txt
settles "a rename inside the mount reaches the drive" \
    '[ -e '"$SITE"'/dir/renamed.txt ] && [ ! -e '"$SITE"'/dir/copy.txt ]'
mkdir dir/inner
echo deep > dir/inner/deep.txt
settles "a file two directories down reaches the drive" \
    '[ "$(cat '"$SITE"'/dir/inner/deep.txt 2>/dev/null)" = "deep" ]'

echo a > r-a.txt
echo b > r-b.txt
mv r-a.txt r-b.txt
settles "a rename over an existing file replaces it" \
    '[ "$(cat '"$SITE"'/r-b.txt 2>/dev/null)" = "a" ] && [ ! -e '"$SITE"'/r-a.txt ]'

echo "中文内容" > "中文名.txt"
settles "a file with a Chinese name reaches the drive" \
    '[ "$(cat "'"$SITE"'/中文名.txt" 2>/dev/null)" = "中文内容" ]'

cp "$WORK/piece.bin" big-write.bin
settles "a 32 MiB file reaches the drive byte for byte" \
    '[ "$(hash '"$SITE"'/big-write.bin 2>/dev/null)" = "'"$(hash "$WORK/piece.bin")"'" ]'

rm written.txt
rm -r dir
settles "a deleted file is gone from the drive" '[ ! -e '"$SITE"'/written.txt ]'
settles "a deleted directory tree is gone from the drive" '[ ! -e '"$SITE"'/dir ]'

# Throughput: the first read of a file the client has not seen yet.
cp "$SITE/big.bin" "$SITE/fresh.bin"
START=$(now)
/bin/dd if=fresh.bin of=/dev/null bs=1m 2>/dev/null
ELAPSED=$(perl -e "print $(now) - $START")
MBPS=$(perl -e "printf '%.0f', 256 / $ELAPSED")
echo "      a fresh 256 MiB file reads in ${ELAPSED}s (about ${MBPS} MB/s)"
check "a fresh 256 MiB file reads at no less than 300 MB/s" \
    "perl -e 'exit($ELAPSED <= 256.0 / 300 ? 0 : 1)'"
rm fresh.bin
check "what was read is what the drive holds" \
    '[ "$(hash big.bin)" = "'"$(hash "$SITE/big.bin")"'" ]'

cd /
/sbin/umount "$MNT"
check "the mount is gone" '! mount | grep -q " on $MNT "'
kill "$SERVER" 2>/dev/null
wait "$SERVER" 2>/dev/null
SERVER=

echo "$((CHECKED - FAILED)) of $CHECKED checks passed."
[ "$FAILED" -eq 0 ]
