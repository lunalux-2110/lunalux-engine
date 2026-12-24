# Sourced by every bench script that names a machine or an address:
#
#   source "$(dirname "$0")/lib-fleet.sh"
#
# Reads scripts/fleet.env (git-ignored; start from scripts/fleet.env.example)
# and exports its LUNALUX_* variables. Fails with one line if it is missing.
# docs/bench.md says what each role in the file is.

_fleet_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
_fleet_file="${LUNALUX_FLEET_ENV:-$_fleet_dir/fleet.env}"
if [ ! -f "$_fleet_file" ]; then
    echo "fleet: $_fleet_file is missing — copy scripts/fleet.env.example to scripts/fleet.env and edit it" >&2
    return 1 2>/dev/null || exit 1
fi
set -a
# shellcheck source=/dev/null
. "$_fleet_file"
set +a
unset _fleet_dir _fleet_file

# Base URL of a converter's API: fleet_converter_url A|B
fleet_converter_url() {
    case "$1" in
        A) echo "http://${LUNALUX_CONVERTER_A}:${LUNALUX_CONVERTER_A_PORT:-8090}" ;;
        B) echo "http://${LUNALUX_CONVERTER_B}:${LUNALUX_CONVERTER_B_PORT:-8090}" ;;
        *) echo "fleet_converter_url: A or B" >&2; return 2 ;;
    esac
}
