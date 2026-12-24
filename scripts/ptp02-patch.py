"""Patch our PTP-locked pattern onto converter A's SDI 1, video and audio.

Separate receivers, per NMOS-FIX-02's bisection: the box refuses any
two-media SDP on one receiver, so each essence is carved out and pushed
to its own.
"""
import json, os, sys, time, urllib.request

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from lib_fleet import fleet

# $LUNALUX_BOX overrides the converter's address, so the bench scripts that
# call this can be driven against a stand-in during development.
def _default_box():
    f = fleet()
    return f"http://{f['LUNALUX_CONVERTER_A']}:{f.get('LUNALUX_CONVERTER_A_PORT', '8090')}"


BOX = os.environ.get("LUNALUX_BOX") or _default_box()
CONN = f"{BOX}/x-nmos/connection/v1.1/single/receivers"
VID = "15ca603c-a351-5d90-86c0-8d965fe6110b"
AUD = "80f27354-3665-54d1-a157-ec3c6337db28"

def req(method, url, body=None):
    data = json.dumps(body).encode() if body is not None else None
    r = urllib.request.Request(url, data=data, method=method,
                               headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(r, timeout=10) as resp:
            return resp.status, json.loads(resp.read() or b"{}")
    except urllib.error.HTTPError as e:
        return e.code, (e.read() or b"").decode()[:400]

def carve(sdp_text, want):
    """One essence out of a combined transport file."""
    lines = sdp_text.replace("\r\n", "\n").split("\n")
    head, sections, cur = [], [], None
    for ln in lines:
        if ln.startswith("m="):
            if cur is not None:
                sections.append(cur)
            cur = [ln]
        elif cur is None:
            head.append(ln)
        else:
            cur.append(ln)
    if cur is not None:
        sections.append(cur)
    for sec in sections:
        if sec[0].startswith(f"m={want}"):
            return "\n".join([l for l in head if l] + sec) + "\n"
    raise SystemExit(f"no m={want} section in the SDP")

def patch(rid, sdp, label):
    body = {
        "master_enable": True,
        "sender_id": None,
        "activation": {"mode": "activate_immediate"},
        "transport_file": {"data": sdp, "type": "application/sdp"},
    }
    code, resp = req("PATCH", f"{CONN}/{rid}/staged", body)
    print(f"{label}: IS-05 PATCH -> {code}")
    if code >= 400:
        print(f"   {resp}")
    return code

sdp = open(sys.argv[1]).read()
video, audio = carve(sdp, "video"), carve(sdp, "audio")
print("audio carve being pushed:")
for l in audio.strip().split("\n"):
    print(f"   {l}")
print()

ok_v = patch(VID, video, "SDI 1      (video)")
ok_a = patch(AUD, audio, "SDI 1/Audio      ")
print()

time.sleep(3)
for rid, label in ((VID, "video"), (AUD, "audio")):
    code, act = req("GET", f"{CONN}/{rid}/active")
    if code == 200:
        tp = act.get("transport_params", [{}])[0]
        print(f"{label:5}: master_enable={act.get('master_enable')} "
              f"rtp_enabled={tp.get('rtp_enabled')} "
              f"group={tp.get('multicast_ip')}:{tp.get('destination_port')} "
              f"src={tp.get('source_ip')}")
sys.exit(0 if (ok_v < 400 and ok_a < 400) else 1)
