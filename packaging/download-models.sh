#!/bin/sh
# Linux counterpart of download-models.ps1 (temporary, phase 1).
# Fetches the whisper model, the Silero VAD model and the Nemotron diarization
# model next to the meeting-notes binary, verifying size and SHA-256.
set -eu

WHISPER_MODEL="${1:-large-v3-turbo-q8_0}"

BASE_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
if [ ! -f "$BASE_DIR/meeting-notes" ]; then
    BASE_DIR=$(dirname -- "$BASE_DIR")
fi
MODELS_DIR="$BASE_DIR/models"
WORK_DIR="$MODELS_DIR/.download"
mkdir -p "$WORK_DIR"

sha256_of() {
    sha256sum "$1" | cut -d' ' -f1
}

is_downloaded() {
    # path sha256 size
    [ -f "$1" ] || return 1
    [ "$(stat -c %s "$1")" = "$3" ] || return 1
    [ "$(sha256_of "$1")" = "$2" ]
}

save_file() {
    # url outfile sha256 size
    if is_downloaded "$2" "$3" "$4"; then
        echo "already ok: $(basename "$2")"
        return
    fi
    tmp="$2.download"
    rm -f "$tmp"
    echo "downloading: $(basename "$2")"
    curl -L --fail --retry 3 -o "$tmp" "$1"
    if ! is_downloaded "$tmp" "$3" "$4"; then
        echo "hash or size mismatch: $1" >&2
        exit 1
    fi
    mv -f "$tmp" "$2"
}

whisper_file='ggml-large-v3.bin'
whisper_sha='64d182b440b98d5203c4f9bd541544d84c605196c4f7b845dfa11fb23594d1e2'
whisper_size=3095033483
case "$WHISPER_MODEL" in
    large-v3) ;;
    large-v3-turbo)
        whisper_file='ggml-large-v3-turbo.bin'
        whisper_sha='1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69'
        whisper_size=1624555275
        ;;
    large-v3-turbo-q8_0)
        whisper_file='ggml-large-v3-turbo-q8_0.bin'
        whisper_sha='317eb69c11673c9de1e1f0d459b253999804ec71ac4c23c17ecf5fbe24e259a1'
        whisper_size=874188075
        ;;
    *)
        echo "unknown model: $WHISPER_MODEL (large-v3 / large-v3-turbo / large-v3-turbo-q8_0)" >&2
        exit 1
        ;;
esac

save_file \
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/$whisper_file" \
    "$MODELS_DIR/$whisper_file" \
    "$whisper_sha" \
    "$whisper_size"

save_file \
    'https://huggingface.co/ggml-org/whisper-vad/resolve/9ffd54a1e1ee413ddf265af9913beaf518d1639b/ggml-silero-v5.1.2.bin' \
    "$MODELS_DIR/ggml-silero-v5.1.2.bin" \
    '29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf' \
    885098

DIARIZE_DIR="$MODELS_DIR/diarize"
mkdir -p "$DIARIZE_DIR"
NEMOTRON_REV='9096d41cb78bba7ac882b96d453e25239eac692b'

save_file \
    "https://huggingface.co/sakasegawa/Nemotron-3-Diarization-GGUF/resolve/$NEMOTRON_REV/Nemotron-3-Diarization-99M-Q8_0.gguf" \
    "$DIARIZE_DIR/Nemotron-3-Diarization-99M-Q8_0.gguf" \
    '336df6350dce2ea5ff06aa6e2b249d331a859ced13305fbb45c44bdb3c0abe20' \
    106179488

save_file \
    "https://huggingface.co/sakasegawa/Nemotron-3-Diarization-GGUF/resolve/$NEMOTRON_REV/LICENSE.OpenMDW-1.1" \
    "$DIARIZE_DIR/LICENSE.OpenMDW-1.1" \
    '2ab44b68365473c112f5092211a38f231cb23e50de68b75a13369adbd76a74df' \
    2619

save_file \
    "https://huggingface.co/sakasegawa/Nemotron-3-Diarization-GGUF/resolve/$NEMOTRON_REV/README.md" \
    "$DIARIZE_DIR/README-Nemotron-3-Diarization.md" \
    'fc810f12483d2b25ab8a93bd240dda3886dab8e0fb5adea28209ff6aa0d3c841' \
    5677

# speech.cpp for Linux (CPU build): libspeech.so.4 plus its libspeech.so symlink.
if [ ! -f "$DIARIZE_DIR/libspeech.so.4" ]; then
    zip_out="$WORK_DIR/speech-0.11.0-linux-x64-cpu.zip"
    save_file \
        'https://github.com/nyosegawa/speech.cpp/releases/download/v0.11.0/speech-0.11.0-linux-x64-cpu.zip' \
        "$zip_out" \
        '9acb8becee605c7bb190d7f56d4d9212232ec311df63735b1938cc86bc4257a1' \
        6487592
    extract_dir="$WORK_DIR/speech-extract"
    rm -rf "$extract_dir"
    mkdir -p "$extract_dir"
    unzip -q "$zip_out" -d "$extract_dir"
    so=$(find "$extract_dir" -name 'libspeech.so.4' | head -1)
    if [ -z "$so" ]; then
        echo "libspeech.so.4 was not found in the speech.cpp archive" >&2
        exit 1
    fi
    cp -f "$so" "$DIARIZE_DIR/libspeech.so.4"
    cp -f "$so" "$DIARIZE_DIR/libspeech.so"
    rm -rf "$extract_dir"
fi

echo "models are ready: $MODELS_DIR"
