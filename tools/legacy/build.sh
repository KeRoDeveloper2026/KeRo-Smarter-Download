#!/usr/bin/env bash
# KeRo Smarter Download for Windows 7 / 8 / 8.1 — built on Linux with MinGW.
#
#   tools/legacy/build.sh <stage dir> <target>
#
# <target> is one of:
#   i686-win7-windows-gnu    (32-bit, runs on every Windows 7/8/8.1)
#   x86_64-win7-windows-gnu  (64-bit Windows 7/8/8.1)
#
# Why this way: the win7 GNU targets link against msvcrt.dll, the C runtime
# that ships with Windows itself, so no Visual C++ redistributable and no
# hand-patched import libraries are needed. The Rust standard library has no
# ready build for these tier-3 targets, so it is compiled from the sources
# of the very Rust in use (-Zbuild-std, enabled on the stable toolchain via
# RUSTC_BOOTSTRAP=1). The app is built with the `legacy-win7` feature: TLS
# comes from rustls inside the program, because the SChannel of Windows
# 7/8/8.1 lacks the TLS 1.3 / ALPN that many sites now require.
#
# <stage dir> receives one file: KeRoDownload-Win7-x86.exe or
# KeRoDownload-Win7-x64.exe (plus its SHA-256 in a .sha256 sidecar).
# Installer packaging consumes the staged files on Windows as before.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
STAGE=$(realpath -m "${1:?usage: build.sh <stage dir> <target>}")
TARGET="${2:?usage: build.sh <stage dir> <target>}"

case "$TARGET" in
  i686-win7-windows-gnu)   ARCH=x86;  TRIPLE_PREFIX=i686-w64-mingw32 ;;
  x86_64-win7-windows-gnu) ARCH=x64;  TRIPLE_PREFIX=x86_64-w64-mingw32 ;;
  *) echo "unknown target: $TARGET (want i686-win7-windows-gnu or x86_64-win7-windows-gnu)" >&2; exit 1 ;;
esac

mkdir -p "$STAGE"

echo "== tools"
for tool in "${TRIPLE_PREFIX}-gcc" "${TRIPLE_PREFIX}-windres" llvm-objdump; do
  command -v "$tool" >/dev/null || {
    echo "missing tool: $tool — install MinGW-w64 and LLVM (e.g. apt-get install -y mingw-w64 llvm)" >&2
    exit 1
  }
done
command -v cargo >/dev/null || { echo "missing tool: cargo (Rust)" >&2; exit 1; }

echo "== Rust standard library sources (for -Zbuild-std)"
SYSROOT=$(rustc --print sysroot)
if [ ! -f "$SYSROOT/lib/rustlib/src/rust/library/std/Cargo.toml" ]; then
  if command -v rustup >/dev/null; then
    rustup component add rust-src
  else
    echo "rust-src component is missing and rustup is not available to add it" >&2
    exit 1
  fi
fi

# windows-targets 0.48 names its MinGW import library only for the pc
# targets; when the lockfile pins it, fetch that exact crate from
# crates.io, verify it against the checksum recorded in Cargo.lock, and
# put its library on the link path. (The link-args flag from
# .cargo/config.toml is repeated here because CARGO_ENCODED_RUSTFLAGS
# replaces the configured rustflags entirely.)
GNU_CRATE=""
case "$TARGET" in
  i686*)   GNU_CRATE=windows_i686_gnu ;;
  x86_64*) GNU_CRATE=windows_x86_64_gnu ;;
esac
SUM=$(awk -v n="$GNU_CRATE" '/^name = /{f=($3=="\""n"\"")} f&&/^version = "0.48.5"/{g=1} g&&/^checksum/{print $3; exit}' "$ROOT/Cargo.lock" | tr -d '"')
if [ -n "${SUM:-}" ]; then
  WORK="${WORK:-$ROOT/build-cache/legacy-winlibs}"
  mkdir -p "$WORK"
  CRATE_FILE="$WORK/$GNU_CRATE-0.48.5.crate"
  if [ ! -f "$CRATE_FILE" ] || ! echo "$SUM  $CRATE_FILE" | sha256sum -c --status -; then
    curl -sSfL --retry 3 -o "$CRATE_FILE.part" "https://static.crates.io/crates/$GNU_CRATE/$GNU_CRATE-0.48.5.crate"
    echo "$SUM  $CRATE_FILE.part" | sha256sum -c --status - || { echo "SHA-256 of $GNU_CRATE is not the expected one" >&2; exit 1; }
    mv "$CRATE_FILE.part" "$CRATE_FILE"
  fi
  LIBDIR="$WORK/$GNU_CRATE-0.48.5/lib"
  if [ ! -d "$LIBDIR" ]; then
    mkdir -p "$WORK/$GNU_CRATE-0.48.5"
    tar -xzf "$CRATE_FILE" -C "$WORK/$GNU_CRATE-0.48.5" --strip-components=1
  fi
  echo "   using $GNU_CRATE 0.48.5 import library from $LIBDIR"

  # SystemParametersInfoForDpi is Windows 10+; remove its import stub from
  # this local copy of the import library. tools/legacy/win7-compat.c
  # provides the symbol instead, on top of SystemParametersInfoW.
  WINLIB=$(echo "$LIBDIR"/libwindows.*.a)
  if nm "$WINLIB" 2>/dev/null | grep -q "SystemParametersInfoForDpi"; then
    MEMBER=$(nm "$WINLIB" | awk '/^[^ \t].*:$/ {m=$0} /SystemParametersInfoForDpi/ {print m; exit}' | tr -d ':')
    "${TRIPLE_PREFIX}-ar" d "$WINLIB" "$MEMBER"
    "${TRIPLE_PREFIX}-ranlib" "$WINLIB"
    echo "   removed the SystemParametersInfoForDpi import stub ($MEMBER); win7-compat.c provides it"
  fi
fi

# The lockfile also carries the 0.52.6 umbrella library (for the newer
# windows-sys/windows crates); it has the same Windows 10+ stub, so give it
# the same treatment and put the patched copy on the link path too.
SUM2=$(awk -v n="$GNU_CRATE" '/^name = /{f=($3=="\""n"\"")} f&&/^version = "0.52.6"/{g=1} g&&/^checksum/{print $3; exit}' "$ROOT/Cargo.lock" | tr -d '"')
LIBDIR2=""
if [ -n "${SUM2:-}" ]; then
  WORK="${WORK:-$ROOT/build-cache/legacy-winlibs}"
  mkdir -p "$WORK"
  CRATE_FILE2="$WORK/$GNU_CRATE-0.52.6.crate"
  if [ ! -f "$CRATE_FILE2" ] || ! echo "$SUM2  $CRATE_FILE2" | sha256sum -c --status -; then
    curl -sSfL --retry 3 -o "$CRATE_FILE2.part" "https://static.crates.io/crates/$GNU_CRATE/$GNU_CRATE-0.52.6.crate"
    echo "$SUM2  $CRATE_FILE2.part" | sha256sum -c --status - || { echo "SHA-256 of $GNU_CRATE 0.52.6 is not the expected one" >&2; exit 1; }
    mv "$CRATE_FILE2.part" "$CRATE_FILE2"
  fi
  LIBDIR2="$WORK/$GNU_CRATE-0.52.6/lib"
  if [ ! -d "$LIBDIR2" ]; then
    mkdir -p "$WORK/$GNU_CRATE-0.52.6"
    tar -xzf "$CRATE_FILE2" -C "$WORK/$GNU_CRATE-0.52.6" --strip-components=1
  fi
  echo "   using $GNU_CRATE 0.52.6 import library from $LIBDIR2"
  WINLIB2=$(echo "$LIBDIR2"/libwindows.*.a)
  if nm "$WINLIB2" 2>/dev/null | grep -q "SystemParametersInfoForDpi"; then
    MEMBER=$(nm "$WINLIB2" | awk '/^[^ \t].*:$/ {m=$0} /SystemParametersInfoForDpi/ {print m; exit}' | tr -d ':')
    "${TRIPLE_PREFIX}-ar" d "$WINLIB2" "$MEMBER"
    "${TRIPLE_PREFIX}-ranlib" "$WINLIB2"
    echo "   removed the SystemParametersInfoForDpi import stub ($MEMBER) from the 0.52.6 library; win7-compat.c provides it"
  fi
fi

# Windows 7 compatibility preparation — the same recipe the MSVC platform
# builds use: retarget the three classic COM functions the windows crates
# bind to combase.dll (Windows 8+) onto ole32.dll, which has provided them
# since Windows 2000, and compile the windows crates with the documented
# windows_slim_errors cfg so no WinRT error APIs (api-ms-win-core-winrt-*)
# are imported. A dedicated CARGO_HOME keeps the patched registry sources
# away from normal builds.
echo "== Windows 7 compatibility preparation"
export CARGO_HOME="$ROOT/build-cache/legacy-cargo"
mkdir -p "$CARGO_HOME"
( cd "$ROOT" && cargo fetch --locked --target "$TARGET" )
for pkg in windows-core-0.62.2 windows-0.62.2 i-slint-backend-winit-1.18.1; do
  if ! ls -d "$CARGO_HOME"/registry/src/*/"$pkg" >/dev/null 2>&1; then
    crate=$(echo "$CARGO_HOME"/registry/cache/*/"$pkg.crate")
    src=$(echo "$CARGO_HOME"/registry/src/*)
    mkdir -p "$src/$pkg"
    tar -xzf "$crate" -C "$src/$pkg" --strip-components=1
    echo "   extracted $pkg sources for patching"
  fi
done
python3 "$ROOT/tools/prepare-win7.py" --cargo-root "$CARGO_HOME"
python3 "$ROOT/tools/legacy/patch-slint-dpi.py" --cargo-root "$CARGO_HOME"

# The windows crates bundle their umbrella import library into their own
# rlibs, so a patched copy on the -L path is not enough for
# SystemParametersInfoForDpi: strip its stub from the registry copies in
# this dedicated CARGO_HOME too, before the build consumes them.
for pkg in "$GNU_CRATE-0.48.5" "$GNU_CRATE-0.52.6"; do
  if ! ls -d "$CARGO_HOME"/registry/src/*/"$pkg" >/dev/null 2>&1; then
    crate=$(echo "$CARGO_HOME"/registry/cache/*/"$pkg.crate")
    src=$(echo "$CARGO_HOME"/registry/src/*)
    if [ -f "$crate" ]; then
      mkdir -p "$src/$pkg"
      tar -xzf "$crate" -C "$src/$pkg" --strip-components=1
      echo "   extracted $pkg for patching"
    fi
  fi
  for lib in "$CARGO_HOME"/registry/src/*/"$pkg"/lib/libwindows.*.a; do
    [ -f "$lib" ] || continue
    if nm "$lib" 2>/dev/null | grep -q "SystemParametersInfoForDpi"; then
      MEMBER=$(nm "$lib" | awk '/^[^ \t].*:$/ {m=$0} /SystemParametersInfoForDpi/ {print m; exit}' | tr -d ':')
      "${TRIPLE_PREFIX}-ar" d "$lib" "$MEMBER"
      "${TRIPLE_PREFIX}-ranlib" "$lib"
      echo "   removed the SystemParametersInfoForDpi stub from the registry copy $pkg ($MEMBER)"
    fi
  done
done

mkdir -p "$ROOT/build-cache"
SHIM_OBJ="$ROOT/build-cache/win7-compat-$ARCH.o"
"${TRIPLE_PREFIX}-gcc" -O2 -c "$ROOT/tools/legacy/win7-compat.c" -o "$SHIM_OBJ"
echo "   built the Windows 7 compatibility shims: $SHIM_OBJ"

# MinGW's own libuser32.a also carries a SystemParametersInfoForDpi stub,
# and the linker reaches it before the shim object; stage a copy without
# that stub and put it first in the library search order (below).
SHIMLIBS="$ROOT/build-cache/shimlibs-$ARCH"
mkdir -p "$SHIMLIBS"
USER32LIB=$("${TRIPLE_PREFIX}-gcc" -print-file-name=libuser32.a)
if [ -f "$USER32LIB" ]; then
  cp "$USER32LIB" "$SHIMLIBS/libuser32.a"
  for _try in 1 2 3; do
    nm "$SHIMLIBS/libuser32.a" 2>/dev/null | grep -q "SystemParametersInfoForDpi" || break
    MEMBER=$(nm "$SHIMLIBS/libuser32.a" | awk '/^[^ \t].*:$/ {m=$0} /SystemParametersInfoForDpi/ {print m; exit}' | tr -d ':')
    "${TRIPLE_PREFIX}-ar" d "$SHIMLIBS/libuser32.a" "$MEMBER"
    "${TRIPLE_PREFIX}-ranlib" "$SHIMLIBS/libuser32.a"
    echo "   removed the SystemParametersInfoForDpi stub from the staged libuser32.a ($MEMBER)"
  done
fi

SEP=$(printf '\037')
ENCODED="-C${SEP}link-args=-static-libgcc -static $SHIM_OBJ${SEP}--cfg${SEP}windows_slim_errors"
if [ -n "${LIBDIR:-}" ]; then
  ENCODED="$ENCODED${SEP}-Lnative=$LIBDIR"
fi
ENCODED="$ENCODED${SEP}-Lnative=$SHIMLIBS"
if [ -n "${LIBDIR2:-}" ]; then
  ENCODED="$ENCODED${SEP}-Lnative=$LIBDIR2"
fi
export CARGO_ENCODED_RUSTFLAGS="$ENCODED"

# winresource does not know the *-win7-windows-gnu triples and would fall
# back to an unprefixed windres that does not exist; name the tools.
export CROSS_COMPILE="${TRIPLE_PREFIX}-"
export WINDRES="${TRIPLE_PREFIX}-windres"
export AR="${TRIPLE_PREFIX}-ar"

echo "== build KeRoDownload for $TARGET (legacy-win7, release)"
cd "$ROOT"
RUSTC_BOOTSTRAP=1 cargo build \
  -Z build-std=std,panic_abort \
  --config 'profile.release.panic="abort"' \
  --target "$TARGET" \
  --release \
  --locked \
  --features legacy-win7 \
  -p swiftget

OUT="KeRoDownload-Win7-$ARCH.exe"
cp "target/$TARGET/release/KeRoDownload.exe" "$STAGE/$OUT"
( cd "$STAGE" && sha256sum "$OUT" > "$OUT.sha256" )
echo "== staged $STAGE/$OUT"
llvm-objdump -f "$STAGE/$OUT" | sed -n '1,6p' || true

echo "== Windows 7 gates (post-Windows-7 imports, embedded resources)"
python3 "$ROOT/tools/check-win7-imports.py" "$STAGE/$OUT" > "$STAGE/$OUT.imports.json"
python3 - "$STAGE/$OUT" <<'PYEOF'
import struct, sys
data = open(sys.argv[1], 'rb').read()
pe = struct.unpack_from('<I', data, 60)[0]
opt = pe + 24
is64 = struct.unpack_from('<H', data, opt)[0] == 0x20b
dirs = opt + (112 if is64 else 96)
rva, size = struct.unpack_from('<II', data, dirs + 16)  # resource directory (index 2)
if not rva or size < 1000:
    raise SystemExit('resource directory missing or too small: no icon/version/manifest embedded')
print(f'resource directory present: {size} bytes (icon, version info, manifest)')
PYEOF
echo "== all Windows 7 gates passed for $OUT"
