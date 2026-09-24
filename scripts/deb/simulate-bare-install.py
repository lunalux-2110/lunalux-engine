#!/usr/bin/env python3
"""Would `apt install ./lunalux_*.deb` pull in what LunaLux needs on a box
that does not have it? (LX-06 acceptance: "a box missing avahi/Vulkan gets
them via the depends, not a runtime crash".)

    python3 scripts/deb/simulate-bare-install.py dist/lunalux_<v>_amd64.deb

No root and no container: a copy of this box's dpkg status with the target
packages removed — and then every package that removal leaves broken,
repeated until apt finds the stripped box consistent — handed to
`apt-get --simulate`. Exits non-zero if any target would not be pulled in."""
import re, subprocess, sys, tempfile, os

deb = sys.argv[1]
targets = {"avahi-daemon", "libavahi-compat-libdnssd1", "libvulkan1",
           "mesa-vulkan-drivers", "xdg-utils", "libxkbcommon-x11-0"}
stanzas = [s for s in open('/var/lib/dpkg/status').read().split('\n\n') if s.strip()]
name = lambda s: s.split('\n', 1)[0].split(': ', 1)[1]
work = tempfile.mkdtemp()
status = os.path.join(work, 'status')
drop = set(targets)

def apt(*args):
    return subprocess.run(['apt-get', '-s', '-o', f'Dir::State::status={status}',
                           '-o', 'Debug::NoLocking=1', *args],
                          capture_output=True, text=True)

for round_ in range(50):
    open(status, 'w').write('\n\n'.join(s for s in stanzas if name(s) not in drop) + '\n')
    r = apt('check')
    broken = set(re.findall(r'^ ([a-z0-9][a-z0-9.+-]*) : (?:Pre-)?Depends', r.stdout + r.stderr, re.M))
    if not broken:
        break
    drop |= broken
print(f"simulated box: {len(stanzas)} installed packages -> {len(stanzas) - len(drop & set(map(name, stanzas)))}")
print("absent there:", ' '.join(sorted(t for t in targets)))
print()
r = apt('install', deb)
out = r.stdout + r.stderr
m = re.search(r'The following NEW packages will be installed:\n((?:  .*\n)+)', out)
print("apt would install, as NEW:" if m else out)
if m:
    new = m.group(1).split()
    print('  ' + ' '.join(new))
    print()
    for t in sorted(targets):
        print(f"  {t:28s} {'pulled in by the Depends' if t in new else 'NOT pulled in'}")
    print()
    print([l for l in out.splitlines() if 'newly installed' in l][0])
    sys.exit(0 if targets <= set(new) else 1)
sys.exit(1)
