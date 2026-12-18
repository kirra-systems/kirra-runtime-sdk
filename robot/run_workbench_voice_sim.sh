#!/usr/bin/env bash
# Local Linux software-in-the-loop demo. All state and dependencies go in target/.
set -euo pipefail
cd "$(dirname "$0")/.."
cache="${CARGO_TARGET_DIR:-$PWD/target}"
mkdir -p "$cache"
cache="$(cd "$cache" && pwd)"
demo="$cache/workbench-voice"
mkdir -p "$demo"
if ! ffmpeg -nostdin -loglevel error -f lavfi -i 'flite=text=ready:voice=slt' -f null -; then
    echo 'Install FFmpeg with the flite speech filter for spoken simulator answers.' >&2
    exit 1
fi
python3 -m venv "$demo/venv"
"$demo/venv/bin/python" -m pip install --quiet 'pywhispercpp==1.5.1' pytest requests 'cryptography>=40'
model="$demo/ggml-tiny.en.bin"
digest='921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f'
if ! printf '%s  %s\n' "$digest" "$model" | sha256sum --check --status 2>/dev/null; then
    temp="$(mktemp "$demo/model.XXXXXXXX")"
    trap 'rm -f "$temp"' EXIT
    curl --fail --location --retry 2 -o "$temp" https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.en.bin
    printf '%s  %s\n' "$digest" "$temp" | sha256sum --check --status
    mv "$temp" "$model"
fi
cargo build --locked -p kirra-sidecars --bin mick_service --bin taj_service --bin mick_chat_service --bin planner_service
cargo build --locked -p kirra-world-sighting-writer -p kirra-world-explain-service
cargo build --locked -p kirra-verifier --bin kirra_verifier_service
cargo build --locked -p kirra-consumer-ffi
export KIRRA_SIM_BIN_DIR="$cache/debug"
exec "$demo/venv/bin/python" robot/workbench_voice/server.py --model "$model" "$@"
