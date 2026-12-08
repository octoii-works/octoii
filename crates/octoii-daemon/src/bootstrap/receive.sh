# Each executable's digest and length precede the concatenated CLI and daemon bytes.
set -efu
umask 077
IFS= read -r cli_digest
IFS= read -r cli_size
IFS= read -r daemon_digest
IFS= read -r daemon_size
check_header() {
    case "$1" in *[!0-9a-f]*) exit 1 ;; esac
    test "${#1}" -eq 64
    case "$2" in ''|*[!0-9]*) exit 1 ;; esac
    test "${#2}" -le 9
    test "$2" -gt 0
    test "$2" -le 268435456
}
check_header "$cli_digest" "$cli_size"
check_header "$daemon_digest" "$daemon_size"
case "${HOME:-}" in /*) ;; *) exit 1 ;; esac

uid=$(id -u)
require_owned_directory() {
    test ! -L "$1"
    test -d "$1"
    test "$(stat -c '%u' -- "$1")" -eq "$uid"
    mode=$(stat -c '%a' -- "$1")
    test "$((0$mode & 022))" -eq 0
}

require_owned_directory "$HOME"
bin="$HOME/.local/bin"
profile="$HOME/.octoii"
test ! -L "$profile"
if [ -e "$profile" ]; then
    require_owned_directory "$profile"
    test "$((0$mode & 077))" -eq 0
    for record in identity authority; do
        test ! -e "$profile/$record"
        test ! -L "$profile/$record"
    done
fi
for directory in "$HOME/.local" "$bin"; do
    if [ ! -e "$directory" ] && [ ! -L "$directory" ]; then
        mkdir -- "$directory"
    fi
    require_owned_directory "$directory"
done
cli="$bin/octoii"
daemon="$bin/octoii-daemon"
for destination in "$cli" "$daemon"; do
    test ! -e "$destination"
    test ! -L "$destination"
done

stage=$(mktemp -d -- "$bin/.octoii-bootstrap.XXXXXXXX")
cli_stage="/proc/$$/fd/3"
daemon_stage="/proc/$$/fd/4"
committed=0
rollback() {
    # Only remove a name that still refers to the exact inode we staged.
    if [ "$committed" -eq 0 ]; then
        if [ ! -L "$cli" ] && [ "$cli_stage" -ef "$cli" ]; then rm -f -- "$cli"; fi
        if [ ! -L "$daemon" ] && [ "$daemon_stage" -ef "$daemon" ]; then rm -f -- "$daemon"; fi
    fi
    rm -f -- "$stage/cli" "$stage/daemon"
    rmdir -- "$stage"
}
trap rollback EXIT
trap 'exit 1' HUP INT TERM
exec 3> "$stage/cli"
exec 4> "$stage/daemon"
head -c "$cli_size" >&3
head -c "$((daemon_size + 1))" >&4

check_payload() {
    count=$(wc -c < "$1")
    test "$count" -eq "$2"
    found=$(sha256sum < "$1")
    test "${found%% *}" = "$3"
    chmod 700 -- "$1"
    sync -f "$1"
}
check_payload "$cli_stage" "$cli_size" "$cli_digest"
check_payload "$daemon_stage" "$daemon_size" "$daemon_digest"

# Resolve the pinned descriptors to their inodes and publish without replacing
# any existing file. Only publish the CLI once the resident is in place.
ln -L -T -- "$daemon_stage" "$daemon"
ln -L -T -- "$cli_stage" "$cli"
sync -f "$bin"
committed=1
