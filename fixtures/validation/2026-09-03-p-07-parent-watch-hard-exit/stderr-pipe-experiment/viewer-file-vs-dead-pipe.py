"""Does the viewer's parent watch survive its stderr being a pipe whose
reader has died? Spawns viewer-dev twice: once with stderr on a file,
once on a pipe held only by this process, and kill -9's the parent."""
import os, subprocess, sys, time, signal

VIEWER = "target/release/viewer-dev"
ENV = dict(os.environ, LUNALUX_CONFIG="/tmp/lunalux-tests-deliberately-absent-settings.toml")

def child_of_a_doomed_parent(mode):
    # A parent that will be kill -9'd, holding the child's stderr the way
    # the mode says.
    code = f'''
import os, subprocess, sys, time
err = subprocess.PIPE if {mode!r} == "pipe" else open("/tmp/p07-{mode}.err", "w")
p = subprocess.Popen([{VIEWER!r}, "--synthetic", "--watch-parent", str(os.getpid())],
                     stdout=subprocess.PIPE if {mode!r} == "pipe" else subprocess.DEVNULL,
                     stderr=err, env={ENV!r})
print(p.pid, flush=True)
time.sleep(120)
'''
    parent = subprocess.Popen([sys.executable, "-c", code], stdout=subprocess.PIPE, text=True)
    child_pid = int(parent.stdout.readline().strip())
    time.sleep(6)  # let the window come up and the watch register
    os.kill(parent.pid, signal.SIGKILL)
    parent.wait()
    deadline = time.time() + 8
    while time.time() < deadline:
        try:
            os.kill(child_pid, 0)
        except ProcessLookupError:
            return f"{mode}: viewer {child_pid} followed its parent down"
        time.sleep(0.2)
    os.kill(child_pid, signal.SIGKILL)
    return f"{mode}: viewer {child_pid} SURVIVED its parent (8s), killed by hand"

for mode in ("file", "pipe"):
    print(child_of_a_doomed_parent(mode), flush=True)
