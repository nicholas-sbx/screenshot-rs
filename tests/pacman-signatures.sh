#!/usr/bin/env bash
# Called only during disposable CI signing, with the temporary signer's GNUPGHOME.
# Exercise the same repo sync/download clients use, without modifying the host.
set -euo pipefail
export LC_ALL=C
repo=$(realpath "$1")
key=${2:?expected ephemeral primary fingerprint}
scratch=$(mktemp -d)
trap 'gpgconf --homedir "$scratch/trust" --kill all || :; rm -rf -- "$scratch"' EXIT
cd "$scratch"
mkdir -m 700 trust
mkdir feed
conf="$scratch/pacman.conf"
cat > "$conf" <<EOF
[options]
Architecture = auto
GPGDir = $scratch/trust
[flatshot-rs]
SigLevel = Required TrustedOnly
Server = file://$scratch/feed
EOF

# A fresh database and cache for every case: a cached success must not hide
# a newly missing signature. Only download, so no package code runs.
probe() {
  local root
  root=$(mktemp -d "$scratch/client.XXXXXX") || return 1
  mkdir -p "$root/db" "$root/cache" || return 1
  pacman --config "$conf" --root "$root" --dbpath "$root/db" --cachedir "$root/cache" \
    --logfile "$root/pacman.log" --noconfirm -Sywdd flatshot-rs > "$scratch/probe.log" 2>&1
}
accept() {
  probe || { cat "$scratch/probe.log" >&2; exit 1; }
}
reject() {
  if probe; then echo "unexpectedly accepted $1" >&2; exit 1; fi
  if ! grep -Ei "$2" "$scratch/probe.log"; then
    echo "unexpected failure for $1" >&2; cat "$scratch/probe.log" >&2; exit 1
  fi
  echo "Rejected $1"
}

cp "$repo"/flatshot-rs.db{,.sig} "$repo"/*.pkg.tar.zst{,.sig} feed/
pacman-key --config "$conf" --init
pacman-key --config "$conf" --add "$repo/flatshot-rs-signing-key.asc"
reject "known but untrusted database signer" 'unknown trust|marginal trust|not trusted'
pacman-key --config "$conf" --lsign-key "$key"
accept

mv feed/flatshot-rs.db.sig "$scratch/valid.sig"
reject "missing database signature" 'missing.*signature|signature.*missing|required signature|\.db\.sig'
cp "$repo"/*.pkg.tar.zst.sig feed/flatshot-rs.db.sig
reject "mismatched database signature" 'invalid.*signature|invalid or corrupted database \(PGP signature\)'
mv "$scratch/valid.sig" feed/flatshot-rs.db.sig
accept

# A signed DB can embed a package signature. Build a new signed DB without
# one and omit the sidecar too, so this specifically exercises PackageRequired.
mkdir unsigned
cp "$repo"/*.pkg.tar.zst unsigned/
(cd unsigned && repo-add --sign --key "$key" flatshot-rs.db.tar.gz ./*.pkg.tar.zst)
mv feed original
mv unsigned feed
reject "unsigned package in a trusted database" 'missing.*signature|signature.*missing|required signature|\.pkg\.tar\.zst\.sig'
