#!/bin/bash
# Bench pass — walk one operator through the human confirmations that no
# API can answer, in one sitting. A guide, not an automation: it prints
# each step and the exact command, you run it (the hold-scripts hold until
# Ctrl-C), and you press Enter to advance. Nothing here waits on hardware
# behind your back, so the 45 s agent cap does not apply — this is yours.
#
#   bash scripts/bench-pass.sh [iface] [domain]
#
# Reference: ../lunalux-meta/workflow/bench-pass-confirmations.md
set -uo pipefail
source "$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/lib-fleet.sh" || exit 1
cd "$(dirname "$0")/.." || exit 1
IFACE="${1:-${LUNALUX_MAC_A_IFACE}}"; DOMAIN="${2:-${LUNALUX_PTP_DOMAIN}}"
OBS_CHECK="../lunalux-obs/scripts/obs05-embed-check.sh"

hr(){ printf '%s\n' "--------------------------------------------------------------------"; }
step(){ echo; hr; echo " STEP $1 — $2"; hr; }
pause(){ printf '\n  [Enter] when this step is done, or Ctrl-C to stop the pass… '; read -r _; }

cat <<INTRO
====================================================================
 Bench pass: the five human confirmations.
 Media NIC: $IFACE   PTP domain: $DOMAIN
 Have the converters on and your SDI monitor on SDI 1.
 Each step prints a command; run it, judge the result with your own
 eyes or ears, then press Enter for the next.
====================================================================
INTRO
pause

step 1 "PTP-04 — the clock page locks"
cat <<T
  In Bench, open the PTP clock section.
  Set NIC = $IFACE, domain = $DOMAIN, click "Follow PTP".
  PASS: state goes green (locked) within ~20s, a live offset in us
        appears, and the grandmaster reads ${LUNALUX_PTP_GM_ID}.
T
pause

step 2 "PTP-05 — the scanner finds your grandmaster"
echo "  Running: scripts/ptp05-scan-check.sh $IFACE"
echo "  PASS: a grandmaster is listed on domain $DOMAIN, undiscovered-domain and all."
pause
bash scripts/ptp05-scan-check.sh "$IFACE" || echo "  (scanner exited non-zero — read its output above)"
pause

step 3 "AUD-01 — the converter's channel map (the +2 offset)"
echo "  Starting the channel-ident sender + patch. Holds until Ctrl-C."
echo "  Walk the monitor across SDI 1's channels; count the beeps on each pair."
echo "  PASS: fill the table it prints — which stream channel lands on which SDI channel."
pause
bash scripts/channel-map-check.sh "$IFACE" "$DOMAIN" || echo "  (channel-map-check exited — read its output above)"
pause

step 4 "OBS-05 — OBS video AND audio out the SDI (eyes + ears)"
if [ -x "$OBS_CHECK" ]; then
    echo "  PTP must still be following (Step 1) and OBS running."
    echo "  Starting: $OBS_CHECK  (holds until Ctrl-C). It patches BOTH"
    echo "  OBS essences onto SDI 1, so watch AND listen:"
    echo "  PASS (video): the OBS PICTURE is on SDI 1 — the eyes-on nobody"
    echo "                has done; every OBS fix only proved the patch (200)."
    echo "  PASS (audio): you HEAR OBS's audio. OBS is on wire ch 1-2; with"
    echo "                the +2 landing (Step 3), listen on SDI 3-4 first."
    pause
    bash "$OBS_CHECK" || echo "  ($OBS_CHECK exited — read its output above)"
else
    echo "  $OBS_CHECK not found — is lunalux-obs checked out beside this repo?"
    echo "  Run it there by hand: scripts/obs05-embed-check.sh"
fi
pause

step 5 "LX-03 — the Linux viewer (at ${LUNALUX_LINUX})"
cat <<T
  This one is at ${LUNALUX_LINUX}, on its own monitor. On that box:
      scripts/lx03-viewer-check.sh
  PASS: you SEE the moving 1080p60 picture, full-screen, no tearing.
  (~30 fps on the overlay's display line = a 30 Hz link — check the
   DisplayPort cable; the panel itself does 60.)
T
echo
hr
echo " Bench pass complete. Tell the session which passed and which surprised you."
echo " The channel map (Step 3) and any OBS silence (Step 4) are the likely finds."
hr
