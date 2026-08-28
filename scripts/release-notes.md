## Installing

Download `LunaLux-<version>.pkg` and double-click it.

**Gatekeeper will refuse to open it on double-click.** This build is
ad-hoc signed, not signed with an Apple Developer ID, so macOS treats it
as from an unidentified developer and blocks it outright rather than
offering its usual "Open Anyway" button. Work around it once:
right-click (or Control-click) the downloaded `.pkg`, choose **Open**,
then click **Open** again in the dialog that appears. After that the
installer runs normally — enter your password once, done. No Terminal,
no tarball, nothing to extract.

The installer places **LunaLux Bench** and **LunaLux Viewer** in
Applications, two command-line tools in `/usr/local/bin`, and grants
one-time packet-capture permission (ADR 0012) as part of the same
install — the one password prompt macOS asks for covers all of it.

**To uninstall:** open **LunaLux Uninstall** from Applications. It asks
for your password once and removes everything: both apps, the CLI
tools, the capture-permission group, and its LaunchDaemon.

**Prefer a tarball?** `lunalux-<version>-macos-arm64.tar.gz` on this
release is the developer artifact `scripts/release.sh` also produces —
extract it and run `./install.sh`. Functionally equivalent, but it's a
terminal workflow; the `.pkg` above is what to hand to someone who isn't
a developer.

Real code signing (a Developer ID Installer certificate) and
notarisation would clear the Gatekeeper warning above for good. That
needs an Apple Developer Program account ($99/year) plus a notarisation
step in CI — not done yet. It is the one remaining thing standing
between "works for me" and "works for a stranger"; tracked as an
owner-costed decision in R-05's SESSION-NOTES.
