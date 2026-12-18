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

export SDL_JOYSTICK_DISABLE_UDEV="${SDL_JOYSTICK_DISABLE_UDEV:-1}"

mkdir -p "$STAGE/linux" "$STAGE/shader-replace"
cp -u "$NATIVE_BIN" "$STAGE/larp-launcher"
cp -u "$VODKA_EXE" "$STAGE/vodka.exe"
[[ -f "$D3DCOMPILER" ]] && cp -u "$D3DCOMPILER" "$STAGE/d3dcompiler_47.dll"
cp -u "$ROOT/linux/run.sh" "$ROOT/linux/setup.sh" "$ROOT/linux/common.sh" "$STAGE/linux/"
cp -au "$SHADERS/." "$STAGE/shader-replace/"
exec "$STAGE/larp-launcher" "$@"
