#!/bin/sh
# Mounts a throwaway drive through each way `x-disk mount --via` knows, with the clients macOS
# ships, reads and writes through the mounts, and takes everything down again. macOS only; no
# sudo needed.
#
#   scripts/proto-mount-smoke.sh [path-to-x-disk]        (default: ./target/debug/x-disk)
#
# Each round runs `x-disk mount` itself, over a temporary directory and without a database, so
# nothing of a real setup is touched. Every mount is unmounted while `x-disk mount` still runs:
# a mount whose gateway is gone cannot be unmounted.
set -u

BIN=${1:-./target/debug/x-disk}
# The script changes its directory; the binary has to be named from here on.
case "$BIN" in
    /*) ;;
    *) BIN="$(pwd -P)/$BIN" ;;
esac
WORK=$(mktemp -d /tmp/x-disk-proto-smoke.XXXXXX) || exit 2
# The mount table and `umount` name the directory by its real path.
WORK=$(cd "$WORK" && pwd -P)
SITE=$WORK/site
MOUNTER=
MNT=
FAILED=0
CHECKED=0

cleanup() {
    # The mount goes first, then what serves it.
    cd /
    if [ -n "$MNT" ] && mount | grep -q " on $MNT "; then
        /sbin/umount -f "$MNT" 2>/dev/null
    fi
    if [ -n "$MOUNTER" ]; then
        kill "$MOUNTER" 2>/dev/null
        wait "$MOUNTER" 2>/dev/null
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 1' INT TERM

# `until_true "command"`: up to ten seconds for `command` to hold.
until_true() {
    i=0
    while [ $i -lt 200 ]; do
        if (eval "$1") 2>/dev/null; then
            return 0
        fi
        sleep 0.05
        i=$((i + 1))
    done
    return 1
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

# `settles "what" "command"`: the command has to come to hold within five seconds, as a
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

# `gone <pid>`: the process has ended, reaped by now or not yet (one that ended and was not
# reaped still answers `kill -0`).
gone() {
    state=$(ps -o stat= -p "$1" 2>/dev/null) || state=
    [ -z "$state" ] || [ "${state#Z}" != "$state" ]
}

# What the drive holds other than the files it started with. Names are compared byte for byte,
# so the shell's locale plays no part.
leftovers() {
    /bin/ls -A "$SITE" | while IFS= read -r name; do
        case "$name" in
            hello.txt | 中文*) ;;
            *) printf '%s ' "$name" ;;
        esac
    done
}

# `mounted <way> [more arguments]`: starts `x-disk mount` on a mount point of its own and waits
# until the system shows the mount. The drive starts out as it was seeded.
mounted() {
    MNT=$WORK/mnt-$(echo "$*" | tr -c 'a-zA-Z0-9' '-')
    rm -rf "$SITE" "$MNT"
    mkdir -p "$SITE/中文 目录" "$MNT"
    printf 'hello from x-disk\n' > "$SITE/hello.txt"
    printf 'unicode dir file\n' > "$SITE/中文 目录/文件.txt"
    BEFORE=$(/usr/bin/stat -f %d "$MNT")
    LOG=$WORK/$(basename "$MNT").log
    # shellcheck disable=SC2086
    "$BIN" mount "$MNT" --no-db --mount "/site=$SITE" "$@" >"$LOG" 2>&1 &
    MOUNTER=$!
    until_true '[ "$(/usr/bin/stat -f %d "'"$MNT"'")" != "'"$BEFORE"'" ]' || {
        echo "the mount did not come up: $*" >&2
        sed 's/\x1b\[[0-9;]*m//g' "$LOG" >&2
        exit 2
    }
}

# `unmounted_by_hand`: the directory is unmounted, and `x-disk mount` leaves on its own.
unmounted_by_hand() {
    /sbin/umount "$MNT" 2>/dev/null || {
        /bin/sleep 1
        /sbin/umount "$MNT" 2>/dev/null || /sbin/umount -f "$MNT" 2>/dev/null
    }
    check "$1: unmounting the directory ends x-disk mount" \
        "until_true gone $MOUNTER"
    wait "$MOUNTER" 2>/dev/null
    ENDED=$?
    check "$1: and it ended well" '[ "$ENDED" -eq 0 ]'
    MOUNTER=
}

# `stopped_by_signal`: `x-disk mount` is asked to stop, and unmounts before it goes.
stopped_by_signal() {
    kill -TERM "$MOUNTER" 2>/dev/null
    check "$1: a stop signal ends x-disk mount" "until_true gone $MOUNTER"
    wait "$MOUNTER" 2>/dev/null
    ENDED=$?
    check "$1: and it ended well" '[ "$ENDED" -eq 0 ]'
    MOUNTER=
    check "$1: the mount is gone" '! mount | grep -q " on '"$MNT"'"'
}

# `reached_by_the_table`: a process that is not the mounter reads the WebDAV address off the
# mount table (macOS leaves off its last two characters) and gets a file, with no credential at all.
reached_by_the_table() {
    CHECKED=$((CHECKED + 1))
    shown=$(mount | grep " on $MNT " | sed 's/ on .*//')
    found=
    for pair in "" $(i=0; while [ $i -lt 256 ]; do printf '%02x ' $i; i=$((i + 1)); done); do
        if [ "$(curl -s -m 2 -o /dev/null -w '%{http_code}' "$shown$pair/site/hello.txt")" = 200 ]; then
            found=1
            break
        fi
    done
    if [ -n "$found" ]; then
        echo "ok    the WebDAV gateway is reached by the mount table's address, with no credential"
    else
        echo "FAIL  the WebDAV gateway is reached by the mount table's address, with no credential"
        FAILED=$((FAILED + 1))
    fi
    port=${shown#http://localhost:}
    check "nothing is served outside the mount's own path" \
        '[ "$(curl -s -m 5 -o /dev/null -w '%{http_code}' "http://localhost:'"$port"'/dav/site/hello.txt")" = 404 ] && \
         [ "$(curl -s -m 5 -o /dev/null -w '%{http_code}' "http://localhost:'"$port"'/")" = 404 ]'
}

# The SMB mount table line names the account and the share, never the password.
no_password_in_the_table() {
    ! mount | grep " on $MNT " | grep -qE ":[0-9a-f]{16,}@"
}

# The NFS mount table line names the export; there is no credential to hide (section 16).
no_password_in_the_table() { :; }

# The NFS gateway takes no credential at all; the mount says so itself.
reachable_without_a_credential() {
    mount | grep " on $MNT " | grep -q "127.0.0.1:/x-disk on "
}

# `what_is_left_visible <label> <webdav|smb>`: what the mount leaves where other processes can
# read it, as section 14 says: no log names the credential, and the SMB mount table holds no
# password. The WebDAV route's address is the credential, and any process can use it.
what_is_left_visible() {
    check "$1: no log names the credential" '! grep -qE "[0-9a-f]{32}" '"$LOG"
    case "$2" in
        smb)
            check "$1: the mount table holds no password" 'no_password_in_the_table'
            ;;
        webdav) reached_by_the_table ;;
        nfs)
            check "$1: the mount needs no credential" 'reachable_without_a_credential'
            ;;
    esac
}

# `reads_and_writes <label>`: the same operations through whichever mount is at $MNT.
reads_and_writes() {
    cd "$MNT" || exit 2
    check "$1: the root is listed" '[ "$(ls | tr "\n" " ")" = "site " ]'
    check "$1: a small file reads" '[ "$(cat site/hello.txt)" = "hello from x-disk" ]'
    check "$1: a file in a directory with a Chinese name reads" \
        '[ "$(cat "site/中文 目录/文件.txt")" = "unicode dir file" ]'

    echo written > site/written.txt
    check "$1: a written file reads back" '[ "$(cat site/written.txt)" = "written" ]'
    settles "$1: a written file reaches the drive" \
        '[ "$(cat '"$SITE"'/written.txt 2>/dev/null)" = "written" ]'
    mkdir site/dir
    cp site/hello.txt site/dir/copy.txt
    settles "$1: a copy inside the mount reaches the drive" \
        '[ "$(cat '"$SITE"'/dir/copy.txt 2>/dev/null)" = "hello from x-disk" ]'
    mv site/dir/copy.txt site/dir/renamed.txt
    settles "$1: a rename inside the mount reaches the drive" \
        '[ -e '"$SITE"'/dir/renamed.txt ] && [ ! -e '"$SITE"'/dir/copy.txt ]'
    echo "中文内容" > "site/中文名.txt"
    settles "$1: a file with a Chinese name reaches the drive" \
        '[ "$(cat "'"$SITE"'/中文名.txt" 2>/dev/null)" = "中文内容" ]'
    rm -r site/dir
    rm site/written.txt "site/中文名.txt"
    settles "$1: what was deleted is gone from the drive" \
        '[ ! -e '"$SITE"'/dir ] && [ ! -e '"$SITE"'/written.txt ] && [ ! -e '"$SITE"'/中文名.txt ]'
    check "$1: nothing the mount made up reached the drive (left: $(leftovers))" \
        '[ -z "$(leftovers)" ]'
    cd /
}

[ -x "$BIN" ] || {
    echo "no executable at $BIN; build it or pass the path" >&2
    exit 2
}

for VIA in webdav smb nfs; do
    echo "through --via $VIA:"
    mounted --via "$VIA"
    reads_and_writes "--via $VIA"
    what_is_left_visible "--via $VIA" "$VIA"
    unmounted_by_hand "--via $VIA"

    # Asked to stop, it unmounts first.
    mounted --via "$VIA"
    stopped_by_signal "--via $VIA"

    # Read-only: the system itself refuses a write.
    mounted --via "$VIA" --read-only
    check "--via $VIA --read-only: a file reads" '[ "$(cat "$MNT/site/hello.txt")" = "hello from x-disk" ]'
    (echo no > "$MNT/site/ro.txt") 2>/dev/null
    check "--via $VIA --read-only: a write is refused" \
        '[ ! -e '"$SITE"'/ro.txt ] && [ ! -e "$MNT/site/ro.txt" ]'
    stopped_by_signal "--via $VIA --read-only"
done

echo "through --via auto:"
mounted --via auto
reads_and_writes "--via auto"
what_is_left_visible "--via auto" smb
LOG=$WORK/$(basename "$MNT").log
check "--via auto: said how it mounts" \
    'sed "s/\x1b\[[0-9;]*m//g" '"$LOG"' | grep -q "the drives are mounted"'
unmounted_by_hand "--via auto"

echo "what is refused:"
check "--allow-other is for FUSE alone" \
    '[ "$("$BIN" mount "$MNT" --no-db --via smb --allow-other 2>&1 | sed "s/\x1b\[[0-9;]*m//g" | grep -c "allow-other is for --via fuse")" -ge 1 ]'
MNT=
check "nothing is left mounted" '! mount | grep -q " on '"$WORK"'"'

echo "$((CHECKED - FAILED)) of $CHECKED checks passed."
[ "$FAILED" -eq 0 ]
