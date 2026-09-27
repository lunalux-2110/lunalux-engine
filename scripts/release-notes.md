## Installing

Download `LunaLux-<version>.pkg` and double-click it.

**The first double-click will be blocked, and macOS will call it
malware. Here's what to do:**

1. Double-click `LunaLux-<version>.pkg`.
2. macOS blocks it: *"Apple could not verify 'LunaLux-\<version\>.pkg' is
   free of malware that may harm your Mac or compromise your privacy."*
   This is not a finding about LunaLux specifically — macOS shows this
   exact message for any software that isn't notarized by Apple, and
   this build isn't (yet). Click **Done**.
3. Open **System Settings → Privacy & Security**, then scroll down to
   the Security section near the bottom. You'll see a line naming the
   blocked installer and an **Open Anyway** button. Click it.
4. Enter your password (or use Touch ID) when asked.
5. A final confirmation dialog appears. Click **Open**.

The installer then runs normally — one more password prompt, which
covers everything the install needs, and you're done.

Right-click → Open, which used to bypass this, **no longer works** on
current macOS for software that fails notarization. Step 3 above,
through Settings, is the only route, and the **Open Anyway** button
only appears there *after* you've hit the block once in step 2 — so
don't go looking for it first.

The installer places **LunaLux Bench**, **LunaLux Viewer** and
**LunaLux Multiview** in Applications, two command-line tools in `/usr/local/bin`, and grants
one-time packet-capture permission (ADR 0012) as part of the same
install — the one password prompt macOS asks for covers all of it.

**You may also see a prompt asking whether "Installer" can access your
Documents (or Desktop, or Downloads) folder.** That's macOS asking on
behalf of the Installer app itself, for whichever folder you put the
downloaded `.pkg` in — it happens to installers generally, regardless
of what they install. LunaLux's installer and apps don't read or write
anything in that folder; it's safe to allow.

**To uninstall:** open **LunaLux Uninstall** from Applications. It asks
for your password once and removes everything: both apps, the CLI
tools, the capture-permission group, and its LaunchDaemon.

**Prefer a tarball?** `lunalux-<version>-macos-arm64.tar.gz` on this
release is the developer artifact `scripts/release.sh` also produces —
extract it and run `./install.sh`. Functionally equivalent, but it's a
terminal workflow; the `.pkg` above is what to hand to someone who isn't
a developer.

Real code signing (a Developer ID Installer certificate) and
notarisation would clear the Gatekeeper warning above for good — not
done yet. It is the one remaining thing standing between "works for me"
and "works for a stranger"; tracked as an owner decision, costed in
R-16's SESSION-NOTES.
