#!/bin/sh
# Build the Linux distribution tarball:
#   sh packaging/build-release-linux.sh [path-to-libspeech.so.4]
#
# Produces dist/meeting-notes-linux-x64.tar.gz with everything except the models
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
OUT="$ROOT/dist/meeting-notes-linux-x64.tar.gz"

LIBSPEECH="${1:-}"
if [ -z "$LIBSPEECH" ]; then
    LIBSPEECH="$ROOT/models/diarize/libspeech.so.4"
fi
[ -f "$LIBSPEECH" ] || { echo "libspeech.so.4 not found: $LIBSPEECH" >&2; exit 1; }

export PATH="$HOME/.cargo/bin:$PATH"
echo "building app (release)..."
(cd "$ROOT/app" && cargo build --release)
echo "building mn-recorder (release)..."
(cd "$ROOT/recorder-rs" && cargo build --release)

rm -rf "$STAGE"
mkdir -p "$STAGE/recorder/bin" "$STAGE/models/diarize" "$STAGE/licenses"

cp "$ROOT/app/target/release/meeting-notes" "$STAGE/meeting-notes"
cp "$ROOT/recorder-rs/target/release/mn-recorder" "$STAGE/recorder/bin/mn-recorder"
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

# backend/dl checks: the binaries must not depend on anything unusual
echo "== ldd meeting-notes =="
ldd "$STAGE/meeting-notes" || true
echo "== ldd mn-recorder =="
ldd "$STAGE/recorder/bin/mn-recorder" || true
echo "== ldd libspeech.so =="
ldd "$STAGE/models/diarize/libspeech.so" || true

(cd "$ROOT/dist" && tar czf "$(basename "$OUT")" meeting-notes-linux-x64)
echo "done: $OUT"
ls -la "$OUT"
