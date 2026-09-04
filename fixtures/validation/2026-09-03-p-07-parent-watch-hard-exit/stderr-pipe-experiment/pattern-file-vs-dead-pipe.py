"""The same file-vs-dead-pipe question for lunalux-pattern."""
import os, subprocess, sys, time, signal

BIN = "target/release/lunalux-pattern"
ENV = dict(os.environ, LUNALUX_CONFIG="/tmp/lunalux-tests-deliberately-absent-settings.toml")
ARGS = ["bars", "--size", "640x360", "--rate", "25", "--dest", "127.0.0.1:41777", "--iface", "lo0"]

def run(mode):
    code = f'''
import os, subprocess, sys, time
if {mode!r} == "pipe":
    out, err = subprocess.PIPE, subprocess.PIPE
else:
    out, err = open("/tmp/p07-pat-{mode}.out", "w"), open("/tmp/p07-pat-{mode}.err", "w")
p = subprocess.Popen([{BIN!r}] + {ARGS!r} + ["--watch-parent", str(os.getpid())],
                     stdout=out, stderr=err, env={ENV!r})
print(p.pid, flush=True)
time.sleep(120)
'''
    parent = subprocess.Popen([sys.executable, "-c", code], stdout=subprocess.PIPE, text=True)
    child = int(parent.stdout.readline().strip())
    time.sleep(4)
    os.kill(parent.pid, signal.SIGKILL); parent.wait()
    deadline = time.time() + 8
    while time.time() < deadline:
        try:
            os.kill(child, 0)
        except ProcessLookupError:
            return f"{mode}: sender {child} followed its parent down"
        time.sleep(0.2)
    os.kill(child, signal.SIGKILL)
    return f"{mode}: sender {child} SURVIVED its parent (8s), killed by hand"

for mode in ("file", "pipe"):
    print(run(mode), flush=True)
