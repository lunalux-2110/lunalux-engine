"""Python side of scripts/lib-fleet.sh: read scripts/fleet.env.

    from lib_fleet import fleet
    f = fleet()          # dict of LUNALUX_* values; environment wins
    f["LUNALUX_MAC_A"]

Exits with one line if the file is missing (copy fleet.env.example).
"""
import os
import sys


def fleet():
    path = os.environ.get("LUNALUX_FLEET_ENV") or os.path.join(os.path.dirname(os.path.abspath(__file__)), "fleet.env")
    if not os.path.isfile(path):
        sys.exit(f"fleet: {path} is missing — copy scripts/fleet.env.example to scripts/fleet.env and edit it")
    out = {}
    for line in open(path):
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        out[k.strip()] = v.strip().strip("\"'")
    for k in list(out):
        out[k] = os.environ.get(k, out[k])
    return out
