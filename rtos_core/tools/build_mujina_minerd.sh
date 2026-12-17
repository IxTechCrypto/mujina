#!/bin/bash
# Cross-compiles mujina-minerd (Rust) for riscv64gc-unknown-linux-gnu with
# the nano3s feature enabled. Run from WSL; paths resolve relative to this
# script.
set -e
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_RISCV64GC_UNKNOWN_LINUX_GNU_LINKER=/home/grant/nano3s-build/rv64gc-gcc
# pkg-config cross-build settings, pointing libudev-sys at the riscv64
# sysroot. RUSTFLAGS builds a fully static binary (crt-static), statically
# linking glibc and libudev.a instead of linking them dynamically.
export PKG_CONFIG_ALLOW_CROSS=1
export PKG_CONFIG_SYSROOT_DIR=/home/grant/riscv64-sysroot
export PKG_CONFIG_PATH=/home/grant/riscv64-sysroot/usr/lib/riscv64-linux-gnu/pkgconfig
export RUSTFLAGS="-C target-feature=+crt-static -C target-cpu=generic-rv64 -L /home/grant/riscv64-sysroot/usr/lib/riscv64-linux-gnu"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
# The Cargo workspace root (Cargo.toml, mujina-miner/) is two levels up
# from this script.
WORKSPACE_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"

# mujina-minerd embeds rtos_core.elf via include_bytes! and pushes it to the
# unit on startup (sync_companion_binaries), rebooting if it differs. Always
# rebuild it from current source so a stale elf can never downgrade Core 1.
echo "[*] Building companion binary: rtos_core.elf..."
bash "$WORKSPACE_ROOT/rtos_core/build_wsl.sh"
export PATH="$HOME/.cargo/bin:$PATH"

echo "[*] Building companion binary: nano3s_ui..."
cd "$WORKSPACE_ROOT/nano3s_ui"
cargo build --release --target riscv64gc-unknown-linux-gnu
riscv64-linux-gnu-strip --strip-all "$WORKSPACE_ROOT/nano3s_ui/target/riscv64gc-unknown-linux-gnu/release/nano3s_ui"

echo "[*] Building companion binary: fb_button..."
cd "$WORKSPACE_ROOT/fb_hijack"
cargo build --release --target riscv64gc-unknown-linux-gnu --bin fb_button
riscv64-linux-gnu-strip --strip-all "$WORKSPACE_ROOT/fb_hijack/target/riscv64gc-unknown-linux-gnu/release/fb_button"

echo "[*] Building companion binary: ble_setup..."
cd "$WORKSPACE_ROOT/mujina-miner"
cargo build --release --target riscv64gc-unknown-linux-gnu --bin ble_setup
BLE_BIN="$WORKSPACE_ROOT/target/riscv64gc-unknown-linux-gnu/release/ble_setup"
riscv64-linux-gnu-strip --strip-all -o "$BLE_BIN.stripped" "$BLE_BIN"
ls -lh "$BLE_BIN.stripped"
echo "[+] Built $BLE_BIN.stripped"

cargo build --release --target riscv64gc-unknown-linux-gnu --features nano3s --bin mujina-minerd
# Built binary path (workspace-rooted target dir).
BIN="$WORKSPACE_ROOT/target/riscv64gc-unknown-linux-gnu/release/mujina-minerd"
echo "[*] Verifying nano3s symbols are linked in..."
strings "$BIN" | grep -c nano3s_ipc_ || { echo "[!] no nano3s_ipc_* symbols found -- feature silently compiled out"; exit 1; }
ls -lh "$BIN"
riscv64-linux-gnu-strip --strip-all -o "$BIN.stripped" "$BIN"
ls -lh "$BIN.stripped"
echo "[+] Built $BIN.stripped"
