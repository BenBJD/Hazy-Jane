#!/usr/bin/env bash
# Minimal Linux/Proton environment wrapper for VODKA's native Tauri launcher.
# Stages a clean portable layout in ~/.local/share/vodka/app (vodka.exe,
# shader-replace/, and linux/*.sh beside larp-launcher) before launching.

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
NATIVE_BIN="$ROOT/launcher/src-tauri/target/release/larp-launcher"
VODKA_EXE="$ROOT/target/x86_64-pc-windows-msvc/release/vodka.exe"
D3DCOMPILER="$ROOT/target/x86_64-pc-windows-msvc/release/d3dcompiler_47.dll"
SHADERS="$ROOT/target/shader-replace"
STAGE="${VODKA_APP_DIR:-$HOME/.local/share/vodka/app}"

export PROTON_ENABLE_NVAPI="${PROTON_ENABLE_NVAPI:-1}"
export VKD3D_CONFIG="${VKD3D_CONFIG:-no_descriptor_heap,pipeline_library_app_cache}"
export VKD3D_DISABLE_EXTENSIONS="${VKD3D_DISABLE_EXTENSIONS:-VK_NV_raw_access_chains}"
export SDL_JOYSTICK_DISABLE_UDEV="${SDL_JOYSTICK_DISABLE_UDEV:-1}"

# 8 GB 3060 Ti VRAM headroom (~1 GB saved vs whole buffers + 512 MB RT positions)
export LARP_WINE_NO_SPARSE="${LARP_WINE_NO_SPARSE:-0}"
export LARP_RT_POSITIONS_MB="${LARP_RT_POSITIONS_MB:-256}"
export LARP_TEX_HEAP_KEEP_SECS="${LARP_TEX_HEAP_KEEP_SECS:-10}"

mkdir -p "$STAGE/linux" "$STAGE/shader-replace"
cp -u "$NATIVE_BIN" "$STAGE/larp-launcher"
cp -u "$VODKA_EXE" "$STAGE/vodka.exe"
[[ -f "$D3DCOMPILER" ]] && cp -u "$D3DCOMPILER" "$STAGE/d3dcompiler_47.dll"
cp -u "$ROOT/linux/run.sh" "$ROOT/linux/setup.sh" "$ROOT/linux/common.sh" "$STAGE/linux/"
cp -au "$SHADERS/." "$STAGE/shader-replace/"
exec "$STAGE/larp-launcher" "$@"
