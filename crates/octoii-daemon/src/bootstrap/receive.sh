# The digest and length are the first two lines of stdin; the rest is the binary.
set -efu
umask 077
IFS= read -r expected
IFS= read -r size
case "$expected" in *[!0-9a-f]*) exit 1 ;; esac
test "${#expected}" -eq 64
case "$size" in ''|*[!0-9]*) exit 1 ;; esac
test "${#size}" -le 9
test "$size" -gt 0
test "$size" -le 268435456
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
test ! -e "$bin/octoii"
test ! -L "$bin/octoii"

stage=$(mktemp -- "$bin/.octoii-bootstrap.XXXXXXXX")
trap 'rm -f -- "$stage"' EXIT
trap 'exit 1' HUP INT TERM
head -c "$((size + 1))" > "$stage"
count=$(wc -c < "$stage")
test "$count" -eq "$size"
found=$(sha256sum < "$stage")
test "${found%% *}" = "$expected"
chmod 700 -- "$stage"
sync -f "$stage"
# Both paths are on the same filesystem. Linking publishes a verified inode
# atomically and refuses to replace an executable that appeared in the meantime.
ln -T -- "$stage" "$bin/octoii"
sync -f "$bin"
