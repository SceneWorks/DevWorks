#!/usr/bin/env bash
set -euo pipefail

work=$1
source_image="$work/pdf/installed"
transport="$work/transport"
base="DevWorks-0.1.0-linux-$ARCH"
image="$work/deb/usr/lib/devworks"

tar -czf "$transport/$base.tar.gz" -C "$source_image" .
mkdir -p "$image" "$work/deb/DEBIAN" "$work/deb/usr/bin" "$work/deb/usr/share/applications"
cp -a "$source_image/." "$image/"
ln -s ../lib/devworks/devworks-desktop "$work/deb/usr/bin/devworks"
cat > "$work/deb/usr/share/applications/devworks.desktop" <<'DESKTOP'
[Desktop Entry]
Type=Application
Name=DevWorks
Exec=devworks
Terminal=false
Categories=Development;
DESKTOP
cat > "$work/deb/DEBIAN/control" <<CONTROL
Package: devworks
Version: 0.1.0
Architecture: $DEB_ARCH
Maintainer: SceneWorks <noreply@github.com>
Depends: libc6 (>= 2.39), libgcc-s1 (>= 4.2), libssl3t64 (>= 3.0.0), libegl1, libgl1, libgl1-mesa-dri, libwayland-client0, libwayland-cursor0, libwayland-egl1, libxkbcommon0, libxkbcommon-x11-0, libx11-6, libx11-xcb1, libxcursor1, libxi6, libxrandr2
Description: DevWorks desktop development workbench
CONTROL
dpkg-deb --root-owner-group --build -Zzstd "$work/deb" "$transport/$base.deb"
test "$(dpkg-deb -f "$transport/$base.deb" Architecture)" = "$DEB_ARCH"
dpkg-deb -x "$transport/$base.deb" "$work/deb-check"
mkdir "$work/tar-check"
tar -xzf "$transport/$base.tar.gz" -C "$work/tar-check"
for package_image in "$work/deb-check/usr/lib/devworks" "$work/tar-check"; do
  cmp "$source_image/devworks-desktop" "$package_image/devworks-desktop"
  cmp "$source_image/devworks-pdf-worker" "$package_image/devworks-pdf-worker"
  "$package_image/devworks-pdf-worker" --check-pdf-worker-memory
  "$package_image/devworks-desktop" --release-evidence | cmp "$transport/release-evidence.json" -
done
