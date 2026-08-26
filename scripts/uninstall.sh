#!/bin/bash
# Removes what install.sh put in place. Equivalent to `install.sh --uninstall`;
# this file exists so "how do I remove this" has an obvious answer without
# reading install.sh's flags first.
#
#   ./uninstall.sh          # undo a plain install.sh run
#   ./uninstall.sh --user   # undo an install.sh --user run
set -u
cd "$(dirname "$0")" || exit 1
exec bash install.sh --uninstall "$@"
