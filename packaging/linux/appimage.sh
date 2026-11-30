#!/bin/bash
# Build an AppImage of the desktop app from the release binary:
#   packaging/linux/appimage.sh <version> <target> <out-dir>
# Writes DataDrop-<version>-<arch>.AppImage and its .zsync (for AppImageUpdate
# and Gear Lever) to <out-dir>.
#
# appimagetool and the AppImage runtime are downloaded at pinned versions and
# checked against their SHA-256. The runtime is the static one, so the AppImage
# runs without libfuse2 (Ubuntu 24.04 and Fedora don't install it).
set -euo pipefail
version="$1"; target="$2"; out="$(cd "$3" && pwd)"
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/../.." && pwd)"
bin="${BIN_DIR:-$root/target/$target/release}"
case "$target" in
  x86_64-*) arch=x86_64 ;;
  aarch64-*) arch=aarch64 ;;
  *) echo "unknown target $target" >&2; exit 1 ;;
esac

tool_version=1.9.1
runtime_version=20251108
declare -A sums=(
  [appimagetool-x86_64]=ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0
  [appimagetool-aarch64]=f0837e7448a0c1e4e650a93bb3e85802546e60654ef287576f46c71c126a9158
  [runtime-x86_64]=2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d
  [runtime-aarch64]=00cbdfcf917cc6c0ff6d3347d59e0ca1f7f45a6df1a428a0d6d8a78664d87444
)
tools="$(mktemp -d)"
fetch() { # name url
  curl -fsSL --retry 3 -o "$tools/$1" "$2"
  echo "${sums[$1]}  $tools/$1" | sha256sum -c --quiet
}
fetch "appimagetool-$arch" \
  "https://github.com/AppImage/appimagetool/releases/download/$tool_version/appimagetool-$arch.AppImage"
fetch "runtime-$arch" \
  "https://github.com/AppImage/type2-runtime/releases/download/$runtime_version/runtime-$arch"
chmod +x "$tools/appimagetool-$arch"

# The AppDir: the app, its launcher, desktop entry and icons.
appdir="$(mktemp -d)/DataDrop.AppDir"
install -Dm755 "$bin/datadrop-gui" "$appdir/usr/bin/datadrop-gui"
install -Dm644 "$here/datadrop.desktop" "$appdir/datadrop.desktop"
install -Dm644 "$here/datadrop.desktop" "$appdir/usr/share/applications/datadrop.desktop"
for s in 16 24 32 48 64 128 256 512; do
  install -Dm644 "$here/../icons/$s.png" "$appdir/usr/share/icons/hicolor/${s}x${s}/apps/datadrop.png"
done
install -Dm644 "$here/../icons/256.png" "$appdir/datadrop.png"
ln -s datadrop.png "$appdir/.DirIcon"
install -Dm644 "$root/LICENSE" "$appdir/usr/share/doc/datadrop/LICENSE"
cat > "$appdir/AppRun" <<'APPRUN'
#!/bin/sh
here="$(dirname "$(readlink -f "$0")")"
exec "$here/usr/bin/datadrop-gui" "$@"
APPRUN
chmod +x "$appdir/AppRun"

name="DataDrop-$version-$arch.AppImage"
# The .zsync is written to the working directory.
cd "$out"
ARCH="$arch" APPIMAGE_EXTRACT_AND_RUN=1 "$tools/appimagetool-$arch" \
  --no-appstream \
  --runtime-file "$tools/runtime-$arch" \
  --updateinformation "gh-releases-zsync|jabba2324|datadrop|latest|DataDrop-*-$arch.AppImage.zsync" \
  "$appdir" "$out/$name"
ls -l "$out/$name"*
