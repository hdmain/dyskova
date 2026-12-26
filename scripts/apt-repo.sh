#!/usr/bin/env bash
# Builds a signed APT repository, ready to be served by any web server.
#   APT_SIGNING_KEY="$(cat private.asc)" scripts/apt-repo.sh FOLDER_WITH_DEBS NEW_FOLDER
# APT_URL is the address shown in the instructions. Needs apt-utils and gnupg.
# A new key (its private part must never get into the repository):
#   gpg --batch --passphrase '' --quick-generate-key 'Dyskova packages' ed25519 sign never
#   gpg --armor --export-secret-keys 'Dyskova packages' >private.asc
set -euo pipefail
[ $# -eq 2 ] || { sed -n '2,8s/^# \?//p' "$0"; exit 2; }
[ -n "${APT_SIGNING_KEY:-}" ] || { echo "APT_SIGNING_KEY is not set" >&2; exit 1; }
URL="${APT_URL:-https://hdmain.github.io/dyskova}"
PACKAGES="$(realpath "$1")"
[ ! -e "$2" ] || { echo "$2 already exists" >&2; exit 1; }
mkdir -p "$2"
cd "$2"

GNUPGHOME="$(mktemp -d)"
export GNUPGHOME
trap 'gpgconf --kill all; rm -rf "$GNUPGHOME"' EXIT
gpg --batch --quiet --import <<<"$APT_SIGNING_KEY"
unset APT_SIGNING_KEY
KEY="$(gpg --batch --list-secret-keys --with-colons | awk -F: '$1 == "fpr" { print $10; exit }')"
[ -n "$KEY" ] || { echo "APT_SIGNING_KEY has no private key" >&2; exit 1; }
gpg --batch --export "$KEY" >dyskova.gpg

shopt -s nullglob
for deb in "$PACKAGES"/*.deb; do
    name="$(dpkg-deb --field "$deb" Package)"
    install -D -m 644 -t "pool/main/$name" "$deb"
done
[ -d pool ] || { echo "no packages in $PACKAGES" >&2; exit 1; }

for arch in amd64 arm64; do
    dir="dists/stable/main/binary-$arch"
    mkdir -p "$dir"
    apt-ftparchive --arch "$arch" packages pool >"$dir/Packages"
    gzip -9 -n -k "$dir/Packages"
    # Under these names an old index cannot be mixed up with a new one by a web cache.
    mkdir -p "$dir/by-hash/SHA256"
    for file in "$dir"/Packages*; do
        sum="$(sha256sum "$file")"
        cp "$file" "$dir/by-hash/SHA256/${sum%% *}"
    done
done
apt-ftparchive \
    -o APT::FTPArchive::Release::Origin=Dyskova \
    -o APT::FTPArchive::Release::Label=Dyskova \
    -o APT::FTPArchive::Release::Suite=stable \
    -o APT::FTPArchive::Release::Codename=stable \
    -o APT::FTPArchive::Release::Architectures="amd64 arm64" \
    -o APT::FTPArchive::Release::Components=main \
    -o APT::FTPArchive::Release::Acquire-By-Hash=yes \
    release dists/stable >"$GNUPGHOME/Release"
mv "$GNUPGHOME/Release" dists/stable/Release
sign=(gpg --batch --yes --local-user "$KEY" --digest-algo SHA512)
"${sign[@]}" --clearsign --output dists/stable/InRelease dists/stable/Release
"${sign[@]}" --armor --detach-sign --output dists/stable/Release.gpg dists/stable/Release

# GitHub Pages must serve the files as they are.
touch .nojekyll
VERSION="$(for deb in pool/main/*/*.deb; do dpkg-deb --field "$deb" Version; done | sort -V | tail -n 1)"
cat >index.html <<HTML
<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Dyskova packages</title>
<style>
body { font: 16px/1.5 system-ui, sans-serif; max-width: 48rem; margin: 3rem auto; padding: 0 1rem; color-scheme: light dark; }
pre { padding: 1rem; overflow-x: auto; background: color-mix(in srgb, currentColor 8%, transparent); border-radius: 6px; }
</style>
<h1>Dyskova packages</h1>
<p>Version $VERSION for Debian 12+ and Ubuntu 22.04+, on x86-64 and ARM64.</p>
<h2>Add this repository</h2>
<pre id="add">curl -fsSL $URL/dyskova.gpg | sudo tee /usr/share/keyrings/dyskova.gpg &gt;/dev/null
echo "deb [signed-by=/usr/share/keyrings/dyskova.gpg] $URL stable main" | sudo tee /etc/apt/sources.list.d/dyskova.list
sudo apt update</pre>
<h2>Install</h2>
<pre>sudo apt install dyskova-server    # on the server
sudo apt install dyskova-client    # on computers that use the disks</pre>
<h2>Update</h2>
<pre>sudo apt update &amp;&amp; sudo apt upgrade</pre>
<p>Key of the signatures: <code>$KEY</code></p>
<p><a href="https://github.com/hdmain/dyskova">Documentation and source code</a></p>
</html>
HTML
echo "repository with version $VERSION, signed by $KEY"
