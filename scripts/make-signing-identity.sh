#!/bin/bash
# Creates this Mac's LunaLux code-signing identity, once (R-45).
#
#   bash scripts/make-signing-identity.sh                 # the login keychain
#   bash scripts/make-signing-identity.sh --keychain PATH # another keychain
#
# Why: every build used to be signed ad hoc (`codesign -s -`). An ad-hoc
# signature's designated requirement is the build's own hash, so to macOS
# each install is a brand-new app — and it asks again: "Allow LunaLux to
# find devices on the local network", and any folder prompt, on every
# machine, after every fleet install. Signed with one certificate, every
# build's requirement is the same —
#
#   identifier "org.lunalux.engine" and certificate leaf = H"<this cert>"
#
# — so macOS remembers an answer from one build to the next.
#
# What it makes: a self-signed certificate named "LunaLux Dev" with the
# code-signing extended key usage, and its private key, in the login
# keychain. Not trusted, and it needs no trust: `codesign` signs with an
# untrusted identity by name, and macOS matches a requirement on the
# certificate's hash, not on whether anyone vouches for it. Gatekeeper
# sees such a build exactly as it saw an ad-hoc one. (Operators' .pkg
# builds get a Developer ID later — R-16's costed decision.)
#
# Run it on the Mac that builds releases (scripts/release.sh,
# scripts/package.sh): the fleet installs what that Mac signs, so that is
# the one certificate every machine's grants are tied to. Other dev Macs
# only need it to sign their own builds.
#
# It is safe to run again: an identity that exists is reported, not
# replaced — a new certificate would be a new requirement, and macOS would
# ask once more everywhere.
set -euo pipefail

NAME="LunaLux Dev"
KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"
if [ "${1:-}" = "--keychain" ] && [ -n "${2:-}" ]; then
    KEYCHAIN="$2"
fi

if [ "$(uname -s)" != "Darwin" ]; then
    echo "make-signing-identity: macOS only — Linux builds are not code-signed." >&2
    exit 1
fi

existing=$(security find-identity -p codesigning "$KEYCHAIN" 2>/dev/null \
    | awk -v name="\"$NAME\"" '$0 ~ name { print $2; exit }')
if [ -n "$existing" ]; then
    echo "make-signing-identity: \"$NAME\" already exists ($existing) in $KEYCHAIN."
    echo "  Builds from scripts/lib-build.sh sign with it. Nothing to do."
    exit 0
fi

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
umask 077

cat >"$WORK/cert.cnf" <<EOF
[req]
distinguished_name = dn
prompt = no
[dn]
CN = $NAME
O = LunaLux 2110
[ext]
basicConstraints = critical,CA:false
keyUsage = critical,digitalSignature
extendedKeyUsage = critical,codeSigning
EOF

echo "==> Making a self-signed code-signing certificate, \"$NAME\" (20 years)"
# /usr/bin/openssl is LibreSSL, whose PKCS#12 `security import` reads; a
# Homebrew OpenSSL 3 would need -legacy for the same file.
/usr/bin/openssl req -x509 -newkey rsa:2048 -nodes -days 7300 \
    -keyout "$WORK/key.pem" -out "$WORK/cert.pem" \
    -config "$WORK/cert.cnf" -extensions ext 2>/dev/null
P12_PASS="lunalux-$$-$RANDOM"
/usr/bin/openssl pkcs12 -export -name "$NAME" \
    -inkey "$WORK/key.pem" -in "$WORK/cert.pem" \
    -out "$WORK/identity.p12" -passout "pass:$P12_PASS"

echo "==> Importing it into $KEYCHAIN"
# -T: codesign may use the private key without asking.
security import "$WORK/identity.p12" -k "$KEYCHAIN" -P "$P12_PASS" -T /usr/bin/codesign >/dev/null

# Since macOS 10.12 a key also carries a partition list, and codesign is
# not on it until the keychain's password says so. Without this, the first
# signing shows "codesign wants to use the key" — answer Always Allow and
# it is done — but a build over SSH cannot answer, and fails.
echo
echo "==> Letting codesign use the key without asking"
if [ -t 0 ]; then
    printf 'Password of %s (your login password, not stored): ' "$(basename "$KEYCHAIN")"
    read -rs KEYCHAIN_PASS
    echo
    if security set-key-partition-list -S apple-tool:,apple:,codesign: -s \
        -k "$KEYCHAIN_PASS" "$KEYCHAIN" >/dev/null 2>&1; then
        echo "  Done."
    else
        echo "  That password was not accepted. The first build will ask instead:"
        echo "  choose Always Allow."
    fi
    unset KEYCHAIN_PASS
else
    echo "  Not a terminal, so not asked. The first build will ask: choose Always"
    echo "  Allow — or run this in a terminal:"
    echo "    security set-key-partition-list -S apple-tool:,apple:,codesign: -s '$KEYCHAIN'"
fi

hash=$(security find-identity -p codesigning "$KEYCHAIN" \
    | awk -v name="\"$NAME\"" '$0 ~ name { print $2; exit }')
echo
echo "make-signing-identity: \"$NAME\" is $hash."
echo "  scripts/release.sh and scripts/package.sh sign with it from now on."
echo "  Every build's designated requirement is now:"
echo "    identifier \"<bundle id>\" and certificate leaf = H\"$(printf '%s' "$hash" | tr 'A-F' 'a-f')\""
echo "  The first install of a build signed this way asks once per machine;"
echo "  later ones do not."
