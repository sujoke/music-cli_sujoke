#!/usr/bin/env sh
# music-cli installer for Linux
# Usage: curl -fsSL https://raw.githubusercontent.com/sujoke/music-cli_sujoke/main/install.sh | sh

set -eu

OWNER="sujoke"
REPO="music-cli_sujoke"
BIN_DIR="${HOME}/.local/bin"
BIN_PATH="${BIN_DIR}/music"

ARCH="$(uname -m)"
case "$ARCH" in
    x86_64|amd64)
        ASSET="music-linux-x86_64"
        ;;
    aarch64|arm64)
        ASSET="music-linux-aarch64"
        ;;
    *)
        echo "Unsupported architecture: $ARCH" >&2
        echo "Build from source instead: cargo build --release" >&2
        exit 1
        ;;
esac

DOWNLOAD_URL="https://github.com/${OWNER}/${REPO}/releases/latest/download/${ASSET}"

echo "Installing music-cli (${ARCH})..."
mkdir -p "$BIN_DIR"

TMP_FILE="${BIN_PATH}.tmp"
if command -v curl >/dev/null 2>&1; then
    curl -fsSL "$DOWNLOAD_URL" -o "$TMP_FILE"
elif command -v wget >/dev/null 2>&1; then
    wget -qO "$TMP_FILE" "$DOWNLOAD_URL"
else
    echo "Error: curl or wget is required." >&2
    exit 1
fi

chmod +x "$TMP_FILE"
mv -f "$TMP_FILE" "$BIN_PATH"

echo ""
echo "Done! music-cli installed to: ${BIN_PATH}"

case ":${PATH}:" in
    *":${BIN_DIR}:"*)
        echo "Run: music"
        ;;
    *)
        echo ""
        echo "Add ${BIN_DIR} to your PATH (for bash/zsh):"
        echo "  export PATH=\"\$HOME/.local/bin:\$PATH\""
        echo "Then run: music"
        ;;
esac
