#!/usr/bin/env bash
# ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━
# Stacker CLI installer
#
# Usage:
#   curl -fsSL https://get.stacker.my/install.sh | bash
#   curl -fsSL https://get.stacker.my/install.sh | bash -s -- --channel beta
#
# get.stacker.my/install.sh is canonical, live since 2026-11-13. It is a
# Cloudflare Worker that mirrors THIS FILE from the main branch - it holds no
# copy, so there is nothing here that can drift out of sync. Source and
# deployment: workers/get-stacker-my/.
#
# Two earlier vanity hosts are dead and must not come back:
# stacker.try.direct/install.sh returns 403, get.stacker.dev does not
# resolve, and get.try.direct does not resolve either. Before changing this
# URL again, check the new one actually serves the file - that is how all
# three of those shipped.
#
# Environment variables:
#   STACKER_INSTALL_DIR  — where to install (default: /usr/local/bin)
#   STACKER_CHANNEL      — release channel: stable, beta (default: stable)
#   STACKER_VERSION      — pin to a specific version (e.g. 0.2.2)
# ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

set -euo pipefail

REPO="trydirect/stacker"
INSTALL_DIR="${STACKER_INSTALL_DIR:-/usr/local/bin}"
CHANNEL="${STACKER_CHANNEL:-stable}"
VERSION="${STACKER_VERSION:-latest}"
BINARY_NAME="stacker"

# ── Helpers ──────────────────────────────────────────

info()  { printf "\033[1;34m▸\033[0m %s\n" "$*"; }
ok()    { printf "\033[1;32m✓\033[0m %s\n" "$*"; }
err()   { printf "\033[1;31m✗\033[0m %s\n" "$*" >&2; exit 1; }

need() {
    command -v "$1" >/dev/null 2>&1 || err "Required command not found: $1"
}

# ── Detect platform ─────────────────────────────────

detect_os() {
    case "$(uname -s)" in
        Linux*)  echo "linux" ;;
        Darwin*) echo "darwin" ;;
        *)       err "Unsupported OS: $(uname -s)" ;;
    esac
}

detect_arch() {
    case "$(uname -m)" in
        x86_64|amd64)  echo "x86_64" ;;
        arm64|aarch64) echo "aarch64" ;;
        *)             err "Unsupported architecture: $(uname -m)" ;;
    esac
}

# ── Resolve version ─────────────────────────────────

resolve_version() {
    if [ "$VERSION" = "latest" ]; then
        need curl
        VERSION=$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
            | grep '"tag_name"' \
            | sed -E 's/.*"v?([^"]+)".*/\1/')
        [ -n "$VERSION" ] || err "Could not determine latest version"
    fi
    echo "$VERSION"
}

# ── Download & install ───────────────────────────────

download_and_install() {
    local os arch version archive_name url tmpdir

    os=$(detect_os)
    arch=$(detect_arch)
    version=$(resolve_version)

    archive_name="stacker-v${version}-${arch}-${os}.tar.gz"
    url="https://github.com/${REPO}/releases/download/v${version}/${archive_name}"

    info "Downloading stacker v${version} for ${os}/${arch}..."
    info "  ${url}"

    need curl
    need tar

    tmpdir=$(mktemp -d)
    trap 'rm -rf "$tmpdir"' EXIT

    curl -fsSL "$url" -o "${tmpdir}/${archive_name}" \
        || err "Download failed. Check the version exists: v${version}"

    tar -xzf "${tmpdir}/${archive_name}" -C "$tmpdir" \
        || err "Extraction failed"

    # Find the binary in the extracted archive
    local bin_path
    bin_path=$(find "$tmpdir" -name "$BINARY_NAME" -type f | head -1)
    [ -n "$bin_path" ] || bin_path=$(find "$tmpdir" -name "stacker-cli" -type f | head -1)
    [ -n "$bin_path" ] || err "Binary not found in archive"

    chmod +x "$bin_path"

    # Install
    if [ -w "$INSTALL_DIR" ]; then
        mv "$bin_path" "${INSTALL_DIR}/${BINARY_NAME}"
    else
        info "Installing to ${INSTALL_DIR} (requires sudo)..."
        sudo mv "$bin_path" "${INSTALL_DIR}/${BINARY_NAME}"
    fi

    ok "Installed stacker v${version} to ${INSTALL_DIR}/${BINARY_NAME}"

    # Clean up temp dir and clear trap before function returns
    # (tmpdir is local — trap must not fire after this point)
    rm -rf "$tmpdir"
    trap - EXIT

    write_user_config
}

# ── Write user config ────────────────────────────────

write_user_config() {
    local config_dir config_file

    config_dir="${XDG_CONFIG_HOME:-${HOME}/.config}/stacker"
    config_file="${config_dir}/config.yml"

    mkdir -p "$config_dir"

    if [ -f "$config_file" ]; then
        info "User config already exists at ${config_file} — skipping"
        return
    fi

    cat > "$config_file" <<'EOF'
# Stacker CLI user configuration
# Priority: CLI flag > environment variable > this file > built-in default

auth_url: https://try.direct/server/user
server_url: https://try.direct/stacker

login:
  browser: true
  provider: gc   # gc = Google, gh = GitHub
EOF

    ok "Wrote default config to ${config_file}"
}

# ── Verify install ───────────────────────────────────

verify() {
    local installed="${INSTALL_DIR}/${BINARY_NAME}" on_path
    # Verify the binary just installed, not whichever `stacker` PATH finds first
    # (an older Homebrew or cargo copy would report its own version).
    ok "Verification: $("$installed" --version)"
    on_path="$(command -v "$BINARY_NAME" 2>/dev/null || true)"
    if [ -z "$on_path" ]; then
        info "Note: ${INSTALL_DIR} may not be in your PATH"
        info "  Add it:  export PATH=\"${INSTALL_DIR}:\$PATH\""
    elif [ "$on_path" != "$installed" ]; then
        info "Warning: \`${BINARY_NAME}\` on your PATH is ${on_path} ($("$on_path" --version 2>/dev/null || echo "unknown version")), not ${installed}"
        info "  Remove the other copy, or put ${INSTALL_DIR} first:  export PATH=\"${INSTALL_DIR}:\$PATH\""
    fi
}

# ── Parse args ───────────────────────────────────────

while [ $# -gt 0 ]; do
    case "$1" in
        --channel)  CHANNEL="$2"; shift 2 ;;
        --version)  VERSION="$2"; shift 2 ;;
        --dir)      INSTALL_DIR="$2"; shift 2 ;;
        --help|-h)
            echo "Usage: install.sh [--channel stable|beta] [--version X.Y.Z] [--dir /path]"
            exit 0
            ;;
        *) err "Unknown option: $1" ;;
    esac
done

# ── Main ─────────────────────────────────────────────

info "Stacker CLI installer"
info "  Channel: ${CHANNEL}"
info "  Install dir: ${INSTALL_DIR}"
echo ""

download_and_install
verify

echo ""
ok "Done! Run 'stacker --help' to get started."
