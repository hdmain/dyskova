# Shared by deploy-test.sh and e2e.sh.
#
# DYSKOVA_TARGET       "ssh" (default) or "local" when the script itself runs as
#                      root on the Linux machine under test
# DYSKOVA_SSH          user@host of the test server, needed for "ssh"
# DYSKOVA_SSH_PORT     SSH port
# DYSKOVA_SSH_ALIAS    known_hosts name of the server, if it is stored under
#                      another address
#
# They can also stand in .dyskova-test.env, which git ignores.
# Authentication uses SSH keys only; these scripts never ask for a password.

[ ! -f .dyskova-test.env ] || . ./.dyskova-test.env

DYSKOVA_TARGET="${DYSKOVA_TARGET:-ssh}"
DYSKOVA_SSH="${DYSKOVA_SSH:-}"
DYSKOVA_SSH_PORT="${DYSKOVA_SSH_PORT:-22}"

SSH_OPTS=(-o BatchMode=yes -o StrictHostKeyChecking=yes -o ConnectTimeout=10)
[ -z "${DYSKOVA_SSH_ALIAS:-}" ] || SSH_OPTS+=(-o "HostKeyAlias=$DYSKOVA_SSH_ALIAS")

die() { echo "error: $*" >&2; exit 1; }

# Runs a script from standard input as root on the test machine.
remote() {
    if [ "$DYSKOVA_TARGET" = local ]; then
        bash -s -- "$@"
    else
        ssh "${SSH_OPTS[@]}" -p "$DYSKOVA_SSH_PORT" "$DYSKOVA_SSH" bash -s -- "$@"
    fi
}

# Copies files into a folder on the test machine.
upload() {
    local dest="${!#}"
    if [ "$DYSKOVA_TARGET" = local ]; then
        cp -- "${@:1:$#-1}" "$dest"
    else
        scp -q "${SSH_OPTS[@]}" -P "$DYSKOVA_SSH_PORT" -- "${@:1:$#-1}" "$DYSKOVA_SSH:$dest"
    fi
}

check_target() {
    [ "$DYSKOVA_TARGET" = local ] || [ -n "$DYSKOVA_SSH" ] ||
        die "set DYSKOVA_SSH=root@HOST to choose the test machine, or DYSKOVA_TARGET=local"
    echo 'test "$(id -u)" = 0' | remote ||
        die "cannot log in to the test machine as root with an SSH key ($DYSKOVA_TARGET $DYSKOVA_SSH)"
}
