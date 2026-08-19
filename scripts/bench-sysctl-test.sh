#!/bin/bash
# Tests whether a bigger kernel dispatch queue fixes 1080p60.
#
# Run it like this (it needs your password once, to change a kernel setting):
#
#     sudo bash scripts/bench-sysctl-test.sh
#
# Before you run it: set the generator to 1080p60.
# It restores the original setting automatically, even if you Ctrl-C.
set -u
KEY=net.link.generic.system.rcvq_maxlen
cd "$(dirname "$0")/.." || exit 1

if [ "$EUID" -ne 0 ]; then
    echo "This one needs sudo (it changes a kernel setting, then puts it back):"
    echo "    sudo bash scripts/bench-sysctl-test.sh"
    exit 1
fi

ORIG=$(sysctl -n "$KEY")
restore() { sysctl -w "$KEY=$ORIG" >/dev/null 2>&1; echo; echo "Kernel setting restored to $ORIG."; }
trap restore EXIT INT TERM

echo "Kernel receive-queue depth is currently: $ORIG"
echo

# Runs are executed as the normal user so output files aren't root-owned.
RUNAS="${SUDO_USER:-$USER}"
run_as_user() { sudo -u "$RUNAS" env "PATH=/Users/$RUNAS/.cargo/bin:$PATH" bash scripts/bench-run.sh; }

for VALUE in "$ORIG" 1024 4096; do
    if [ "$VALUE" != "$ORIG" ]; then
        echo "================================================"
        echo "Setting queue depth to $VALUE ..."
        if ! sysctl -w "$KEY=$VALUE" >/dev/null 2>&1; then
            echo "✗ The system refused to change this setting. Nothing more to try here."
            break
        fi
        echo "Now: $(sysctl -n "$KEY")"
    else
        echo "================================================"
        echo "Baseline run at the current setting ($ORIG)"
    fi
    echo
    SECS=30 run_as_user
    echo
done

echo "================================================"
echo "Done. Compare the loss percentages printed above:"
echo "  - if loss drops as the number goes up, this setting is the fix"
echo "  - if loss stays ~50%, it is not, and the BPF path is next"
