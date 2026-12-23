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
# backend-dl: the ggml cpu backend is built once per cpu family (x64/sse42/
# sandybridge/.../sapphirerapids) and the best one is dlopen'ed at run time,
# so the same package is fast on new machines and still runs on pre-AVX ones.
# The exe finds libwhisper/libggml next to itself through the $ORIGIN rpath
# (single quotes keep $ORIGIN literal for the linker).
# --disable-new-dtags makes it DT_RPATH: DT_RUNPATH would not apply to the
# transitive libggml-base.so.0 dependency. (cargo rustc passes the flag only to
# the final crate, so dependencies do not
# need a rebuild; single quotes keep $ORIGIN literal for the linker)
echo "building app (release, backend-dl)..."
(cd "$ROOT/app" && cargo rustc --release --features backend-dl -- -C 'link-arg=-Wl,-rpath,$ORIGIN,--disable-new-dtags')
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
# Linux 版には Windows 専用の部品（NAudio・dotnet）の表記は要らない
cp "$ROOT"/packaging/licenses/whisper.cpp-LICENSE.txt "$STAGE/licenses/" 2>/dev/null || true
# libspeech.so は speech.cpp（MIT）からのビルド。ライセンスはビルド元から取れる時だけ入れる
for lic in "$HOME/speech.cpp/LICENSE" "$HOME/speech.cpp/LICENSE.md"; do
    [ -f "$lic" ] && cp "$lic" "$STAGE/licenses/speech.cpp-LICENSE.txt" && break
done

COMMIT=$(git -C "$ROOT" rev-parse --short HEAD 2>/dev/null || true)
if [ -n "$COMMIT" ] && [ -n "$(git -C "$ROOT" status --porcelain 2>/dev/null)" ]; then
    COMMIT="$COMMIT-dirty"
fi
cat > "$STAGE/BUILD-INFO.txt" <<EOF
version=$VERSION
backend=linux-x64-cpu
commit=${COMMIT:-unknown}
built_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
EOF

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
