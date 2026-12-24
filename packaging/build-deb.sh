#!/bin/sh
# Builds one Debian package from a finished binary.
#   packaging/build-deb.sh server|client amd64|arm64 FOLDER_WITH_BINARIES OUTPUT_FOLDER
# VERSION replaces the version from Cargo.toml.
set -eu
kind="$1" arch="$2" bin="$3" out="$4"
here="$(cd "$(dirname "$0")" && pwd)"
version="${VERSION:-$(sed -n 's/^version = "\(.*\)"$/\1/p' "$here/../Cargo.toml" | head -n 1)}"
package="dyskova-$kind"
root="$(mktemp -d)"
trap 'rm -rf "$root"' EXIT
chmod 755 "$root"

install -d "$root/DEBIAN" "$root/usr/bin" "$root/usr/lib/systemd/system" "$root/usr/share/doc/$package"
case "$kind" in
    server)
        program=dyskova-server unit=dyskova-server.service
        depends="libc6 (>= 2.35), libgcc-s1, passwd, ca-certificates"
        summary="virtual disks backed by encrypted cloud storage (server)"
        details=" Stores the chunks of virtual disks in local folders, S3, WebDAV or Google
 Drive, encrypts them, and offers a web panel over HTTPS."
        install -d "$root/etc/dyskova"
        install -m 644 "$here/server/server.toml" "$root/etc/dyskova/server.toml"
        echo /etc/dyskova/server.toml >"$root/DEBIAN/conffiles"
        ;;
    client)
        program=dyskova unit=dyskova-client@.service
        depends="libc6 (>= 2.35), libgcc-s1, fuse3"
        summary="virtual disks backed by encrypted cloud storage (client)"
        details=" Mounts virtual disks of a Dyskova server and keeps a small local cache, so
 files in use open quickly and work offline."
        ;;
    *) echo "unknown package $kind" >&2; exit 2 ;;
esac
install -m 755 "$bin/$program" "$root/usr/bin/$program"
install -m 644 "$here/$kind/$unit" "$root/usr/lib/systemd/system/$unit"
install -m 644 "$here/copyright" "$root/usr/share/doc/$package/copyright"
for script in postinst prerm postrm; do
    install -m 755 "$here/$kind/$script" "$root/DEBIAN/$script"
done
cat >"$root/DEBIAN/control" <<CONTROL
Package: $package
Version: $version
Architecture: $arch
Maintainer: Dyskova developers <dyskova@localhost>
Section: net
Priority: optional
Depends: $depends
Installed-Size: $(du -sk "$root/usr" | cut -f1)
Description: $summary
$details
CONTROL
(cd "$root" && find usr etc -type f 2>/dev/null | sort | xargs md5sum >DEBIAN/md5sums)
mkdir -p "$out"
dpkg-deb --build --root-owner-group -Zxz "$root" "$out/${package}_${version}_${arch}.deb"
