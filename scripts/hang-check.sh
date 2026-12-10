#!/bin/sh
# Regression check: tudi stays responsive next to a dead network mount.
#
#   scripts/hang-check.sh [--debug]
#
# Uses the release build (`cargo build --release -p tudi-gui` first): a
# debug build spends over a second building its first window.
# Mounts a FUSE filesystem that never answers (sshfs whose ssh never
# connects: every call on it blocks in the kernel, even SIGKILL does not
# end it) and runs tudi in a private headless gnome-shell
# (scripts/headless.sh) with the hang watchdog at 1 s. HOME is a sandbox
# and the dead mount sits in it (`~/mnt/dead`), so the private session's
# gvfs volume monitor shows it, and hangs on it, as on a real desktop.
# tudi opens the dead mount three times (more than it has listing threads),
# then a local folder.
#
# Rendering uses cairo: with the sandbox HOME the GL shader cache is empty
# every run, and compiling shaders for the first frame alone can take over
# a second on NVIDIA.
#
# Fails when the main loop stalled for a second (a hang report was
# written), when the local folder was not listed afterwards, or when the
# dead folder was not reported as not responding.
# Needs sshfs and fusermount3 (no root).
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
BUILD=--release
[ "${1:-}" = "--debug" ] && BUILD=
command -v sshfs >/dev/null || { echo "hang-check: sshfs not installed" >&2; exit 2; }

# Not tmpfs-specific, just private: a fresh directory.
W=$(mktemp -d "${TMPDIR:-/tmp}/tudi-hang.XXXXXX")
H="$W/home"
D="$H/mnt/dead"
mkdir -p "$D" "$H/local/a-folder" "$W/state" "$W/config"
touch "$H/local/file-1" "$H/local/file-2"
printf '#!/bin/sh\nexec sleep 100000\n' >"$W/never-ssh"
chmod +x "$W/never-ssh"

cleanup() {
    # Killing the sshfs daemon aborts the connection: blocked calls fail.
    pkill -KILL -f "ssh_command=$W/never-ssh" 2>/dev/null || true
    pkill -KILL -f "$W/never-ssh" 2>/dev/null || true
    sleep 0.5
    fusermount3 -uz "$D" 2>/dev/null || true
    [ -n "${TUDI_HANG_KEEP:-}" ] && echo "kept $W" || rm -rf "$W"
}
trap cleanup EXIT INT TERM

sshfs -o delay_connect -o "ssh_command=$W/never-ssh" nohost:/ "$D"

script="wait 1000; nav $D; wait 300; nav $D/x; wait 300; nav $D/y"
script="$script; wait 6000; dump; nav $H/local; wait 2000; dump; quit"
out="$W/out.txt"
HOME="$H" XDG_STATE_HOME="$W/state" XDG_CONFIG_HOME="$W/config" \
TUDI_HANG_SECS=1 GDK_DEBUG=no-portals GSK_RENDERER=cairo TUDI_HEADLESS_TIMEOUT=90 \
TUDI_DEV_SCRIPT="$script" \
    "$ROOT/scripts/headless.sh" $BUILD >"$out" 2>&1 &
run=$!

# Wait for the second dump, then end the dead mount so tudi (whose
# stuck threads are in the kernel) can exit.
i=0
while [ "$(grep -c '^status:' "$out" 2>/dev/null || true)" -lt 2 ] && [ $i -lt 900 ]; do
    sleep 0.1
    i=$((i + 1))
done
sleep 0.5
pkill -KILL -f "ssh_command=$W/never-ssh" 2>/dev/null || true
wait $run || true

fail=0
dead_status=$(grep '^status:' "$out" | sed -n 1p)
local_list=$(grep '^list ' "$out" | sed -n 2p)
case "$dead_status" in
*"not responding"*) echo "ok: dead mount reported: $dead_status" ;;
*) echo "FAIL: dead mount not reported as not responding: '$dead_status'"; fail=1 ;;
esac
case "$local_list" in
*a-folder*file-1*|*file-1*a-folder*) echo "ok: local folder listed: $local_list" ;;
*) echo "FAIL: local folder not listed after the dead mount: '$local_list'"; fail=1 ;;
esac
if ls "$W/state/tudi"/hang-*.log >/dev/null 2>&1; then
    for f in "$W/state/tudi"/hang-*.log; do
        echo "FAIL: main loop stalled; $f:"
        sed -n '1p;/<-- main/p' "$f"
        awk '/^Thread 1 /,/^$/' "$f" | grep -m8 ' in tudi_\| in g_\| in gio' || true
    done
    fail=1
else
    echo "ok: the main loop never stalled for 1 s"
fi
[ $fail = 0 ] || { echo "--- output"; cat "$out"; }
exit $fail
