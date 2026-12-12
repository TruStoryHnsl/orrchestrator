#!/usr/bin/env bash
# orrchestrator install — one-shot best-practices installer.
#
# What it does:
#   1. Builds target/release/orrchestrator and orrch-mcp-server if missing or stale
#   2. Seeds orrchestrator's own config, ~/.config/orrchestrator/launch.env
#      (never clobbers an existing one)
#
# What it must never do (ruling 2026-12-11): write anything outside this repo and
# orrchestrator's own config directory. No ~/.claude commands, no ~/.local/bin
# symlinks or copies, no systemd units, no hooks. orrchestrator governs only the
# processes it spawns; run it by path: packaging/bin/orrchestrator
#
# Re-running is safe — every step is idempotent.

set -euo pipefail

APP_NAME="orrchestrator"
REPO_ROOT="$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" && pwd)"
PKG_BIN_DIR="$REPO_ROOT/packaging/bin"
PKG_CFG_DIR="$REPO_ROOT/packaging/config"

CFG_DIR="$HOME/.config/$APP_NAME"
CFG_FILE="$CFG_DIR/launch.env"

cyan() { printf '\033[36m%s\033[0m\n' "$*"; }
green() { printf '\033[32m%s\033[0m\n' "$*"; }
yellow() { printf '\033[33m%s\033[0m\n' "$*"; }

cyan "[1/2] Build check"
BINARY="$REPO_ROOT/target/release/$APP_NAME"
NEED_BUILD=0
if [[ ! -x "$BINARY" ]]; then
    NEED_BUILD=1
else
    NEWEST_SRC=$(find "$REPO_ROOT/src" "$REPO_ROOT/crates" "$REPO_ROOT"/Cargo.toml -name '*.rs' -o -name 'Cargo.toml' 2>/dev/null \
        | xargs -I{} stat -c '%Y' {} 2>/dev/null | sort -rn | head -1)
    BIN_MTIME=$(stat -c '%Y' "$BINARY")
    if [[ "${NEWEST_SRC:-0}" -gt "$BIN_MTIME" ]]; then
        NEED_BUILD=1
    fi
fi
if [[ "$NEED_BUILD" == "1" ]]; then
    yellow "      source newer than binary — building (cargo build --release)"
    (cd "$REPO_ROOT" && cargo build --release)
    green "      built"
else
    green "      binary is current"
fi

MCP_BIN="$REPO_ROOT/target/release/orrch-mcp-server"
if [[ ! -x "$MCP_BIN" || "$NEED_BUILD" == "1" ]]; then
    (cd "$REPO_ROOT" && cargo build --release -p orrch-mcp --bin orrch-mcp-server)
    green "      built orrch-mcp-server (used from target/release, beside the main binary)"
fi

cyan "[2/2] Config"
mkdir -p "$CFG_DIR"
if [[ -f "$CFG_FILE" ]]; then
    green "      $CFG_FILE already exists (left untouched)"
else
    cp "$PKG_CFG_DIR/launch.env.example" "$CFG_FILE"
    green "      seeded $CFG_FILE from template"
fi

echo
green "✔ orrchestrator built"
echo "  Run:                $PKG_BIN_DIR/$APP_NAME"
echo "  Live-reload dev:    $PKG_BIN_DIR/$APP_NAME-dev"
echo "  Config:             $CFG_FILE"
