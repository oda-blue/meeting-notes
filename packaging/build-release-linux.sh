#!/bin/sh
# Build the Linux distribution tarball:
#   sh packaging/build-release-linux.sh [path-to-libspeech.so.4]
#
# Produces dist/meeting-notes-v<version>-linux-x64.tar.gz with everything except the models
# (download-models.sh is included instead).
#
# libspeech.so.4 is the diarization library, built from speech.cpp v0.11.0 for
# generic x86-64 (no AVX) with:
#   cmake -B build -DGGML_NATIVE=OFF -DGGML_AVX=OFF -DGGML_AVX2=OFF \
#     -DGGML_AVX512=OFF -DGGML_FMA=OFF -DGGML_F16C=OFF -DGGML_BMI2=OFF \
#     -DGGML_SSE42=ON -DGGML_CUDA=OFF -DGGML_VULKAN=OFF
# If not given as an argument, it is searched in models/diarize of this repo.
set -eu

ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
STAGE="$ROOT/dist/meeting-notes-linux-x64"
VERSION=$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$ROOT/app/Cargo.toml" | head -1)
[ -n "$VERSION" ] || { echo "version not found in app/Cargo.toml" >&2; exit 1; }
OUT="$ROOT/dist/meeting-notes-v$VERSION-linux-x64.tar.gz"

LIBSPEECH="${1:-}"
if [ -z "$LIBSPEECH" ]; then
    LIBSPEECH="$ROOT/models/diarize/libspeech.so.4"
fi
[ -f "$LIBSPEECH" ] || { echo "libspeech.so.4 not found: $LIBSPEECH" >&2; exit 1; }

export PATH="$HOME/.cargo/bin:$PATH"

# Panic and assertion messages carry source paths. Keep the builder's home
# folder out of the distributed binaries, as the Windows build already does.
CARGO_HOME_FOR_MAP="${CARGO_HOME:-$HOME/.cargo}"
RUST_REMAP="--remap-path-prefix=$CARGO_HOME_FOR_MAP=deps --remap-path-prefix=$ROOT=meeting-notes"
RUST_SYSROOT=$(rustc --print sysroot 2>/dev/null || true)
if [ -n "$RUST_SYSROOT" ]; then
    RUST_REMAP="$RUST_REMAP --remap-path-prefix=$RUST_SYSROOT=rust"
fi
export RUSTFLAGS="$RUST_REMAP"
FILE_MAP="-ffile-prefix-map=$ROOT=meeting-notes -fmacro-prefix-map=$ROOT=meeting-notes -fdebug-prefix-map=$ROOT=meeting-notes"
export CFLAGS="$FILE_MAP"
export CXXFLAGS="$FILE_MAP"

# Ubuntu 24.04 has glibc 2.39. Building on a newer Ubuntu can otherwise
# silently produce a package that needs glibc 2.43 only for atan2f/sqrtf.
# Link those two float calls through small compatibility wrappers, then check
# the finished package below. The object is PIC so it can go into the shared
# whisper/ggml libraries as well as into the executable.
COMPAT_C="$ROOT/packaging/glibc-compat.c"
COMPAT_O="$ROOT/app/target/glibc-compat.o"
mkdir -p "$(dirname "$COMPAT_O")"
cc -O2 -fPIC -c "$COMPAT_C" -o "$COMPAT_O"
export CMAKE_SHARED_LINKER_FLAGS="$COMPAT_O -Wl,--wrap=sqrtf -Wl,--wrap=atan2f"
# The per-CPU backends are CMake MODULE libraries (dlopen plugins), so they
# use a separate linker flag variable. They are the ones that call sqrtf.
export CMAKE_MODULE_LINKER_FLAGS="$COMPAT_O -Wl,--wrap=sqrtf -Wl,--wrap=atan2f"

# backend-dl: the ggml cpu backend is built once per cpu family (x64/sse42/
# sandybridge/.../sapphirerapids) and the best one is dlopen'ed at run time,
# so the same package is fast on new machines and still runs on pre-AVX ones.
# The exe finds libwhisper/libggml next to itself through the $ORIGIN rpath
# (single quotes keep $ORIGIN literal for the linker).
# --disable-new-dtags makes it DT_RPATH: DT_RUNPATH would not apply to the
# transitive libggml-base.so.0 dependency. cargo rustc passes those flags only
# to the final crate; the shared whisper/ggml libraries get their wrappers
# through CMAKE_SHARED_LINKER_FLAGS above.
# cargo/cmake do not notice a newly introduced linker environment variable in
# an existing target directory. A distribution build must not silently reuse
# whisper/ggml objects linked without the compatibility wrappers.
echo "cleaning whisper-rs-sys build artifacts..."
(cd "$ROOT/app" && cargo clean -p whisper-rs-sys --release)

echo "building app (release, backend-dl)..."
(cd "$ROOT/app" && cargo rustc --release --features backend-dl -- \
    -C 'link-arg=-Wl,-rpath,$ORIGIN,--disable-new-dtags' \
    -C "link-arg=$COMPAT_O" \
    -C 'link-arg=-Wl,--wrap=sqrtf' \
    -C 'link-arg=-Wl,--wrap=atan2f')
echo "building mn-recorder (release)..."
(cd "$ROOT/recorder-rs" && cargo build --release)

rm -rf "$STAGE"
mkdir -p "$STAGE/recorder/bin" "$STAGE/models/diarize" "$STAGE/licenses"

cp "$ROOT/app/target/release/meeting-notes" "$STAGE/meeting-notes"
cp "$ROOT/recorder-rs/target/release/mn-recorder" "$STAGE/recorder/bin/mn-recorder"

# ggml/whisper shared libraries and the cpu variants, flat next to the exe
# (ggml scans the exe's folder for libggml-cpu-*.so and picks the best score)
CPU_REF=$(find "$ROOT/app/target/release/build/whisper-rs-sys" -name 'libggml-cpu-x64.so' -path '*/out/bin/*' -printf '%T@ %p\n' 2>/dev/null | sort -nr | head -1 | cut -d' ' -f2-)
[ -n "$CPU_REF" ] || { echo "libggml-cpu-x64.so not found; backend-dl build missing?" >&2; exit 1; }
BIN_DIR=$(dirname "$CPU_REF")
LIB_DIR=$(dirname "$BIN_DIR")/lib
[ -d "$LIB_DIR" ] || LIB_DIR="$BIN_DIR"
cp "$BIN_DIR"/libggml-cpu-*.so "$STAGE/"
for base in whisper ggml ggml-base; do
    real=$(ls "$LIB_DIR"/lib${base}.so.*.* 2>/dev/null | sort -V | tail -1)
    [ -n "$real" ] || real=$(ls "$LIB_DIR"/lib${base}.so.* 2>/dev/null | sort -V | tail -1)
    [ -n "$real" ] || { echo "lib${base} not found in $LIB_DIR" >&2; exit 1; }
    soname=$(objdump -p "$real" | awk '/SONAME/ {print $2}')
    cp "$real" "$STAGE/$soname"
done
cp "$LIBSPEECH" "$STAGE/models/diarize/libspeech.so.4"
cp "$LIBSPEECH" "$STAGE/models/diarize/libspeech.so"
cp "$ROOT/packaging/download-models.sh" "$STAGE/download-models.sh"
cp "$ROOT/packaging/README.dist-linux.txt" "$STAGE/README.txt"
cp -r "$ROOT/app/prompts" "$STAGE/prompts"
cp "$ROOT/LICENSE" "$STAGE/LICENSE.txt"
cp "$ROOT/THIRD-PARTY-NOTICES.txt" "$STAGE/THIRD-PARTY-NOTICES.txt"
# The Linux package does not include the Windows-only NAudio/dotnet parts.
cp "$ROOT"/packaging/licenses/whisper.cpp-LICENSE.txt "$STAGE/licenses/"
# libspeech.so is built from speech.cpp (MIT). Always include the license text.
cp "$ROOT"/packaging/licenses/speech.cpp-LICENSE.txt "$STAGE/licenses/"

COMMIT=$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || true)
if [ -n "$COMMIT" ] && [ -n "$(git -C "$ROOT" status --porcelain 2>/dev/null)" ]; then
    COMMIT="$COMMIT-dirty"
fi
cat > "$STAGE/BUILD-INFO.txt" <<EOF_BUILDINFO
version=$VERSION
backend=linux-x64-cpu
commit=${COMMIT:-unknown}
built_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
EOF_BUILDINFO

# Ubuntu 24.04 compatibility check. objdump prints versioned undefined
# symbols; GLIBC_2.39 is the newest version a package for Ubuntu 24.04 may use.
echo "== glibc requirements =="
glibc_bad=0
for f in "$STAGE/meeting-notes" "$STAGE/recorder/bin/mn-recorder" \
    "$STAGE"/libwhisper.so.* "$STAGE"/libggml.so.* "$STAGE"/libggml-base.so.* \
    "$STAGE"/libggml-cpu-*.so "$STAGE/models/diarize/libspeech.so.4"; do
    [ -f "$f" ] || continue
    max=$(objdump -T "$f" 2>/dev/null | sed -n 's/.*(GLIBC_\([0-9][0-9.]*\)).*/\1/p' | sort -Vu | tail -1)
    [ -n "$max" ] || continue
    newest=$(printf '%s\n' "2.39" "$max" | sort -V | tail -1)
    echo "$(basename "$f"): GLIBC_$max"
    if [ "$newest" != "2.39" ]; then
        echo "error: $(basename "$f") needs GLIBC_$max, newer than Ubuntu 24.04's 2.39" >&2
        glibc_bad=1
    fi
done
[ "$glibc_bad" -eq 0 ] || exit 1

# Builder paths are not secrets, but they are machine-specific noise in a
# public artifact. The remap flags above should leave none behind.
echo "== embedded build paths =="
path_bad=0
for f in "$STAGE/meeting-notes" "$STAGE/recorder/bin/mn-recorder" \
    "$STAGE"/libwhisper.so.* "$STAGE"/libggml.so.* "$STAGE"/libggml-base.so.* \
    "$STAGE"/libggml-cpu-*.so "$STAGE/models/diarize/libspeech.so.4"; do
    [ -f "$f" ] || continue
    if grep -a -q -e "$HOME" -e "$ROOT" "$f"; then
        echo "error: $(basename "$f") contains a builder path" >&2
        path_bad=1
    fi
done
[ "$path_bad" -eq 0 ] || exit 1
echo "no builder paths found"

# backend/dl checks: the binaries must not depend on anything unusual
echo "== ldd meeting-notes =="
ldd "$STAGE/meeting-notes" || true
echo "== ldd mn-recorder =="
ldd "$STAGE/recorder/bin/mn-recorder" || true
echo "== ldd libspeech.so =="
ldd "$STAGE/models/diarize/libspeech.so" || true

rm -f "$OUT"
(cd "$ROOT/dist" && tar czf "$(basename "$OUT")" meeting-notes-linux-x64)
echo "done: $OUT"
ls -la "$OUT"
