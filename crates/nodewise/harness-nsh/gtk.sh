# Written by nodewise: GTK 4's development files and the variables a build that links GTK needs.
# Sourced by build.sh and window.sh. The system's own (libgtk-4-dev on Debian and Ubuntu, gtk4-devel
# on Fedora, found by pkg-config) are used as they are; without them, on Fedora, they are unpacked
# once per machine into nodewise's cache folder (`NODEWISE_GTK_DIR`; nothing is installed).
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
SHARED="${NODEWISE_SHARED_DIR:-$CARGO_TARGET_DIR}"
G="${NODEWISE_GTK_DIR:-$SHARED/gtk-dev}"
# A copy already unpacked stays in use: every build of a project must link the same GTK files.
if ! [ -f "$G/complete-2" ]; then
  if pkg-config --exists gtk4 graphene-gobject-1.0 2>/dev/null; then
    return 0
  fi
  if ! command -v dnf >/dev/null 2>&1; then
    echo "nodewise: GTK 4's development files are missing (pkg-config finds no gtk4): install libgtk-4-dev (Debian, Ubuntu) or gtk4-devel (Fedora)" >&2
    exit 1
  fi
fi
mkdir -p "$(dirname "$G")"
# One unpacking at a time: two projects may build at once.
exec 8>"$G.lock"
flock 8
# With them, the development files of all that GTK's pkg-config files name (glib, cairo, pango,
# X11...), found by name, so a machine with the GTK runtime and no -devel package builds it.
if ! [ -f "$G/complete-2" ]; then
  rpms="$G.rpm"
  rm -rf "$G" "$rpms"
  mkdir -p "$G" "$rpms"
  want="gtk4 gtk4-devel graphene-devel"
  for round in 1 2 3 4 5 6 7 8 9 10; do
    dnf download -q --destdir "$rpms" --arch x86_64 --arch noarch $want >&2
    for rpm in "$rpms"/*.rpm; do
      [ -e "$rpm.done" ] && continue
      (cd "$G" && rpm2cpio "$rpm" | cpio -idmu --quiet 2>/dev/null)
      touch "$rpm.done"
    done
    # One folder of pkg-config files, each pointing at this copy.
    mkdir -p "$G/usr/lib64/pkgconfig"
    if [ -d "$G/usr/share/pkgconfig" ]; then cp --update=none "$G"/usr/share/pkgconfig/*.pc "$G/usr/lib64/pkgconfig/"; fi
    for pc in "$G"/usr/lib64/pkgconfig/*.pc; do sed -i "s|^prefix=/usr\$|prefix=$G/usr|" "$pc"; done
    missing=$(PKG_CONFIG_LIBDIR="$G/usr/lib64/pkgconfig" PKG_CONFIG_PATH= pkg-config --cflags --libs gtk4 graphene-gobject-1.0 2>&1 >/dev/null |
      grep -oP "Package '\K[^']+(?=', required by)|Package \K\S+(?= was not found)" | sort -u || true)
    [ -z "$missing" ] && break
    want=$(for m in $missing; do printf 'pkgconfig(%s) ' "$m"; done)
  done
  # A -devel package's `libx.so` points at the runtime's `libx.so.N`: the machine's.
  for l in "$G"/usr/lib64/*.so; do
    if [ -L "$l" ] && ! [ -e "$l" ] && [ -e "/usr/lib64/$(basename "$(readlink "$l")")" ]; then
      ln -sf "/usr/lib64/$(basename "$(readlink "$l")")" "$l"
    fi
  done
  touch "$G/complete-2"
fi
flock -u 8
export PKG_CONFIG_PATH=$G/usr/lib64/pkgconfig LIBRARY_PATH=$G/usr/lib64
export RUSTFLAGS="${RUSTFLAGS:--L native=$G/usr/lib64 -C link-arg=-Wl,--allow-shlib-undefined}"
