#!/usr/bin/env bash
# Builds the Linux CPU backend package for hosted models: llama-server, layer-engine (for models shared between
# Workers) and the backend module, from the llama.cpp release the module pins.
#   scripts/build-llm-engine.sh <output directory>
# Leaves engine/ (the files) and the package zip with its metainfo there, and prints the values the catalog pins.
# The result needs the C and C++ libraries of the system it was built on, or newer: build releases on the oldest
# distribution to support.
# Needs git, cmake, a C++ compiler, cargo and protoc. LLAMA_CPP_DIR uses an existing checkout of the release.
# CMAKE_ARGS adds options, for example "-DGGML_VULKAN=ON" together with MODULE=hivemind-llm-backend-llamacpp-vulkan.
set -euo pipefail

REPO=$(cd "$(dirname "$0")/.." && pwd)
[ $# -eq 1 ] || { echo "usage: $0 <output directory>" >&2; exit 2; }
mkdir -p "$1"
OUT=$(cd "$1" && pwd)
MODULE=${MODULE:-hivemind-llm-backend-llamacpp}
PLATFORM="linux-$(uname -m | sed 's/x86_64/x64/; s/aarch64/arm64/')"
TAG=$(sed -n 's/^pub const ENGINE_VERSION: &str = "\(b[0-9]*\)";$/\1/p' \
    "$REPO/hivemind-rs/crates/llm-backend-llamacpp-core/src/lib.rs")
# The commit the tag named when it was pinned; a moved tag must not change what is shipped.
COMMIT=cd959bae99ff4bed22bef2604f45241c09bbb8c8

SRC=${LLAMA_CPP_DIR:-$OUT/llama.cpp}
[ -d "$SRC" ] || git clone -q --depth 1 --branch "$TAG" https://github.com/ggml-org/llama.cpp.git "$SRC"
[ "$(git -C "$SRC" rev-parse HEAD)" = "$COMMIT" ] || { echo "$SRC is not llama.cpp $TAG ($COMMIT)" >&2; exit 1; }

# shellcheck disable=SC2086 # CMAKE_ARGS is a list
cmake -S "$REPO/native/layer-engine" -B "$OUT/build" -DLLAMA_CPP_DIR="$SRC" -DCMAKE_BUILD_TYPE=Release \
    ${CMAKE_ARGS:-} >"$OUT/cmake.log"
cmake --build "$OUT/build" -j "${JOBS:-$(nproc)}" --target layer-engine llama-server >"$OUT/build.log"

rm -rf "$OUT/engine"
mkdir "$OUT/engine"
cp -a "$OUT/build/bin/." "$OUT/engine/"
cp "$SRC/LICENSE" "$OUT/engine/LICENSE.llama.cpp"

cd "$REPO/hivemind-rs"
cargo build --release -p "$MODULE" -p hivemind-llm-runtime --bin llm-local --lib
TARGET=${CARGO_TARGET_DIR:-target}
"$TARGET/release/llm-local" package-backend --module "$TARGET/release/lib${MODULE//-/_}.so" \
    --engine-dir "$OUT/engine" --out "$OUT/${MODULE#hivemind-llm-backend-}-$PLATFORM.zip" --metainfo-dir "$OUT" |
    sed "1s/{/{\n  \"engine_version\": \"$TAG\",/" | tee "$OUT/package.json"
