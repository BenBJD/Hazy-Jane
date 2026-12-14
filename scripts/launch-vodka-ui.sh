#!/usr/bin/env bash
# Minimal Linux/Proton environment wrapper for VODKA's desktop launcher UI.
# Uses the native Tauri launcher when built, falling back to linux/launcher.py.
# Leaves VODKA engine/VRAM/graphics settings at defaults (controlled by UI / F10).

set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
NATIVE_BIN="$ROOT/launcher/src-tauri/target/release/larp-launcher"

export PROTON_ENABLE_NVAPI="${PROTON_ENABLE_NVAPI:-1}"
export VKD3D_CONFIG="${VKD3D_CONFIG:-no_descriptor_heap,pipeline_library_app_cache}"
export VKD3D_DISABLE_EXTENSIONS="${VKD3D_DISABLE_EXTENSIONS:-VK_NV_raw_access_chains}"
export SDL_JOYSTICK_DISABLE_UDEV="${SDL_JOYSTICK_DISABLE_UDEV:-1}"
export LARP_DLSS_PATH="${LARP_DLSS_PATH:-$HOME/Games/victory-prefix/drive_c/users/steamuser/AppData/Local/larp/nvidia-sdk/Streamline/bin/x64}"

if [[ -x "$NATIVE_BIN" ]]; then
    exec "$NATIVE_BIN" "$@"
fi
exec python3 -B "$ROOT/linux/launcher.py" "$@"
