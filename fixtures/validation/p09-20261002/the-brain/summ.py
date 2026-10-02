import json, sys, os, glob
for d in sorted(sys.argv[1:]):
    recs=[json.loads(l) for l in open(os.path.join(d,"run.jsonl")) if l.strip()]
    ticks=[r for r in recs if r.get("kind")=="sender_tick"]
    last=ticks[-1] if ticks else {}
    skips=[(r["uptime_ms"], r["slots_skipped"]) for r in recs if r.get("event")=="sender_drops" and r.get("slots_skipped")]
    start=recs[0]["at"][11:19]
    mach=open(os.path.join(d,"machine.txt")).read().split("\n")
    load=mach[1].split("load average:")[-1].strip() if len(mach)>1 else ""
    top=[l.split()[1]+":"+l.split()[0] for l in mach[3:6] if l.strip()]
    print(f"{os.path.basename(d):24} {start} skipped={last.get('slots_skipped')} late={last.get('tx_late', last.get('packets_late','?'))} skips_total={sum(n for _,n in skips)} skip_events={len(skips)} load={load} top={top}")
