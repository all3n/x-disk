#!/bin/sh
# Mounts a throwaway x-disk gateway with the SMB client macOS ships (mount_smbfs), reads and
# writes through the mount, and takes everything down again. macOS only; no sudo needed.
#
#   scripts/smb-mount-smoke.sh [path-to-x-disk]        (default: ./target/debug/x-disk)
#
# The gateway runs without a database, over a temporary directory, with an account made up for
# the run, on 127.0.0.1:${PORT:-14450} for SMB and on the port after it for the control plane and
# WebDAV, so nothing of a real setup is touched. The mount is taken down before the gateway is
# stopped: a mount whose server is gone cannot be unmounted.
set -u

BIN=${1:-./target/debug/x-disk}
PORT=${PORT:-14450}
BASE=http://127.0.0.1:$((PORT + 1))
ACCOUNT=smbtest
TOKEN=throwaway-token-for-the-smoke-test
SHARE=xdisk
WORK=$(mktemp -d /tmp/x-disk-smb-smoke.XXXXXX) || exit 2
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
# gateway uploads a file that was left alone.
settles() {
    CHECKED=$((CHECKED + 1))
    if until_true "$2"; then
        echo "ok    $1"
    else
        echo "FAIL  $1"
        FAILED=$((FAILED + 1))
    fi
}

# The length the WebDAV gateway reports for a file: what the console would show.
# What the drive holds at the end, other than the files the test means to leave. Names are
# compared byte for byte, so the shell's locale plays no part.
leftovers() {
    /bin/ls -A "$SITE" | while IFS= read -r name; do
        case "$name" in
            big.bin | hello.txt | r-b.txt | up-32m.bin | 中文*) ;;
            *) printf '%s ' "$name" ;;
        esac
    done
}

dav_length() {
    curl -s -m 10 -u ":$TOKEN" -X PROPFIND -H "Depth: 0" "$BASE/dav/site/$1" \
        | tr -d '\n' | sed -n 's/.*<D:getcontentlength>\([0-9]*\)<\/D:getcontentlength>.*/\1/p'
}

[ -x "$BIN" ] || {
    echo "no executable at $BIN; build it or pass the path" >&2
    exit 2
}
for taken in "$PORT" "$((PORT + 1))"; do
    if lsof -nP -iTCP:"$taken" -sTCP:LISTEN 2>/dev/null | grep -q .; then
        echo "something already listens on port $taken; set PORT to a free pair" >&2
        exit 2
    fi
done
mkdir -p "$SITE" "$MNT"

# What the mount starts out with.
printf 'hello from x-disk\n' > "$SITE/hello.txt"
mkdir -p "$SITE/中文 目录"
printf 'unicode dir file\n' > "$SITE/中文 目录/文件.txt"
head -c 268435456 /dev/urandom > "$SITE/big.bin"
head -c 33554432 /dev/urandom > "$WORK/piece.bin"
# Read once the mount is up, and never before: what the client reads then comes from the gateway.
cp "$SITE/big.bin" "$SITE/fresh.bin"

# A gateway of its own, without a database. The account's password is the token, as no password
# of its own is given.
env -u X_DISK_API_TOKEN -u X_DISK_MASTER_KEY -u X_DISK_DATABASE_URL -u X_DISK_CACHE_DIR \
    -u X_DISK_WEB_DIR -u X_DISK_SMB_PASSWORD "$BIN" serve --no-db --mount "/site=$SITE" \
    --bind "127.0.0.1:$((PORT + 1))" --api-token "$TOKEN" \
    --smb-bind "127.0.0.1:$PORT" --smb-user "$ACCOUNT" --smb-share "$SHARE" \
    >"$WORK/gateway.log" 2>&1 &
SERVER=$!
until_true "curl -s -o /dev/null -m 1 $BASE/api/v1/health" || {
    echo "the gateway did not come up on $BASE" >&2
    cat "$WORK/gateway.log" >&2
    exit 2
}

if ! /sbin/mount_smbfs -N "//$ACCOUNT:$TOKEN@127.0.0.1:$PORT/$SHARE" "$MNT"; then
    echo "mount_smbfs failed" >&2
    cat "$WORK/gateway.log" >&2
    exit 2
fi
cd "$MNT" || exit 2

echo "through the mount at $MNT:"
check "the share root lists the drives" '[ "$(ls | tr "\n" " ")" = "site " ]'
check "a small file reads" '[ "$(cat site/hello.txt)" = "hello from x-disk" ]'
check "a file in a directory with a Chinese name reads" \
    '[ "$(cat "site/中文 目录/文件.txt")" = "unicode dir file" ]'

echo written-via-mount > site/written.txt
check "a written file reads back" '[ "$(cat site/written.txt)" = "written-via-mount" ]'
settles "a written file reaches the drive" \
    '[ "$(cat '"$SITE"'/written.txt 2>/dev/null)" = "written-via-mount" ]'
printf 'line two\n' >> site/written.txt
settles "an append reaches the drive" \
    '[ "$(cat '"$SITE"'/written.txt 2>/dev/null | tr "\n" "|")" = "written-via-mount|line two|" ]'

# What the mount stages is what the other gateways of the process see (section 12): a file just
# written is whole through the WebDAV gateway, before the drive holds it.
cp "$WORK/piece.bin" site/up-32m.bin
check "a file just written is whole through the WebDAV gateway" \
    '[ "$(dav_length up-32m.bin)" = "33554432" ]'
settles "a 32 MiB file reaches the drive byte for byte" \
    '[ "$(hash '"$SITE"'/up-32m.bin 2>/dev/null)" = "'"$(hash "$WORK/piece.bin")"'" ]'

mkdir site/dir
cp site/hello.txt site/dir/copy.txt
settles "a copy inside the mount reaches the drive" \
    '[ "$(cat '"$SITE"'/dir/copy.txt 2>/dev/null)" = "hello from x-disk" ]'
mv site/dir/copy.txt site/dir/renamed.txt
settles "a rename inside the mount reaches the drive" \
    '[ -e '"$SITE"'/dir/renamed.txt ] && [ ! -e '"$SITE"'/dir/copy.txt ]'
mkdir site/dir/inner
echo deep > site/dir/inner/deep.txt
settles "a file two directories down reaches the drive" \
    '[ "$(cat '"$SITE"'/dir/inner/deep.txt 2>/dev/null)" = "deep" ]'

echo a > site/r-a.txt
echo b > site/r-b.txt
mv site/r-a.txt site/r-b.txt
settles "a rename over an existing file replaces it" \
    '[ "$(cat '"$SITE"'/r-b.txt 2>/dev/null)" = "a" ] && [ ! -e '"$SITE"'/r-a.txt ]'

echo "中文内容" > "site/中文名.txt"
settles "a file with a Chinese name reaches the drive" \
    '[ "$(cat "'"$SITE"'/中文名.txt" 2>/dev/null)" = "中文内容" ]'

# Throughput: the first read of a file the client has not seen yet. It was put on the drive
# before the mount came up, as a client hears of a name it was given when the mount was listed.
START=$(now)
/bin/dd if=site/fresh.bin of=/dev/null bs=1m 2>/dev/null
ELAPSED=$(perl -e "print $(now) - $START")
MBPS=$(perl -e "printf '%.0f', 256 / $ELAPSED")
echo "      a fresh 256 MiB file reads in ${ELAPSED}s (about ${MBPS} MB/s)"
check "what was read is what the drive holds" \
    '[ "$(hash site/big.bin)" = "'"$(hash "$SITE/big.bin")"'" ]'
rm site/fresh.bin

rm site/written.txt
rm -r site/dir
settles "a deleted file is gone from the drive" '[ ! -e '"$SITE"'/written.txt ]'
settles "a deleted directory tree is gone from the drive" '[ ! -e '"$SITE"'/dir ]'
LEFT=$(leftovers)
check "nothing the mount made up reached the drive (left: $LEFT)" '[ -z "$LEFT" ]' 

cd /
/sbin/umount "$MNT"
check "the mount is gone" '! mount | grep -q " on $MNT "'
kill "$SERVER" 2>/dev/null
wait "$SERVER" 2>/dev/null
SERVER=
check "the gateway took the stop signal without a panic" \
    '! grep -q panicked "$WORK/gateway.log"'

echo "$((CHECKED - FAILED)) of $CHECKED checks passed."
[ "$FAILED" -eq 0 ]
