#!/usr/bin/env bash
# Build and install the release binary.
#
# Usage:
#   ./scripts/build-install.sh                    # run pre-flight checks, build+install, health check
#   ./scripts/build-install.sh --skip-checks      # skip pre-flight checks (fast path)
#   ./scripts/build-install.sh /custom/dir        # install to a custom directory
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
# Build from the workspace root whatever the caller's working directory.
cd "$REPO_ROOT"

SKIP_CHECKS=0
POSITIONAL=()
for arg in "$@"; do
  case "$arg" in
    --skip-checks) SKIP_CHECKS=1 ;;
    *) POSITIONAL+=("$arg") ;;
  esac
done

INSTALL_DIR="${POSITIONAL[0]:-$HOME/bin}"
BIN_NAME="void"

if [ "$SKIP_CHECKS" -eq 0 ]; then
  echo "==> Running pre-flight checks (fmt/clippy/test)…"
  "$SCRIPT_DIR/check.sh"
else
  echo "==> Skipping pre-flight checks (--skip-checks)"
fi

echo "==> Building release binary…"
cargo build --release --locked

# Honour CARGO_TARGET_DIR / build.target-dir (e.g. a target dir shared by
# several worktrees) instead of assuming ./target.
TARGET_DIR="$(cargo metadata --no-deps --format-version 1 --locked \
  | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
SRC="${TARGET_DIR:-target}/release/$BIN_NAME"
DEST="$INSTALL_DIR/$BIN_NAME"

# Check the build output before touching anything that is running.
if [ ! -f "$SRC" ]; then
  echo "Error: release binary not found at $SRC" >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"

# Stage the new binary next to the destination first: a temp file + atomic
# rename means zombie processes holding the old inode don't block new
# executions (macOS keeps the old inode alive for them).
TMP_DEST="$INSTALL_DIR/.$BIN_NAME.tmp.$$"
trap 'rm -f "$TMP_DEST"' EXIT
cp "$SRC" "$TMP_DEST"
chmod 755 "$TMP_DEST"

# macOS: strip quarantine / provenance attributes that block unsigned binaries
if [ "$(uname)" = "Darwin" ]; then
  xattr -cr "$TMP_DEST" 2>/dev/null || true
fi

# Stop a running sync daemon right before replacing the binary (a running
# process with a replaced executable can enter uninterruptible sleep on macOS
# when the kernel pages in code from the old inode), and remember to start it
# again afterwards.
DAEMON_WAS_RUNNING=0
stop_daemon_with() {
  if "$1" sync --stop 2>&1 | grep -q "Sync daemon stopped"; then
    DAEMON_WAS_RUNNING=1
    echo "==> Stopped running sync daemon ($1)"
  fi
}
if [ -x "$DEST" ]; then
  stop_daemon_with "$DEST"
fi

# If void is also installed via Homebrew, its symlink in the brew prefix can
# shadow this local build (or conflict with it, if you install into that
# prefix), depending on PATH order. Stop its daemon and unlink it so the freshly
# built binary is the one that runs. The formula stays installed — restore the
# Homebrew version any time with `brew link void`.
if command -v brew >/dev/null 2>&1 && brew list --formula 2>/dev/null | grep -qx "$BIN_NAME"; then
  BREW_BIN="$(brew --prefix)/bin/$BIN_NAME"
  if [ -x "$BREW_BIN" ]; then
    stop_daemon_with "$BREW_BIN"
  fi
  echo "==> Homebrew $BIN_NAME detected — unlinking so the local build takes precedence"
  brew unlink "$BIN_NAME" >/dev/null 2>&1 || true
  echo "    (restore it later with: brew link $BIN_NAME)"
fi

mv -f "$TMP_DEST" "$DEST"
trap - EXIT

echo "==> Installed $BIN_NAME → $DEST"

if [ "$DAEMON_WAS_RUNNING" -eq 1 ]; then
  echo "==> Restarting sync daemon…"
  "$DEST" sync --daemon || echo "Warning: could not restart the sync daemon; run \`void sync --daemon\`." >&2
fi

echo "==> Running post-install health check…"
# The install succeeded; an unhealthy connection is reported, not fatal.
if ! "$DEST" doctor --non-interactive; then
  echo "Warning: \`void doctor\` reported issues (see above). The binary is installed." >&2
fi

# Check PATH
if ! echo "$PATH" | tr ':' '\n' | grep -qx "$INSTALL_DIR"; then
  SHELL_RC="$HOME/.bashrc"
  if [ -n "${ZSH_VERSION:-}" ] || [[ "${SHELL:-}" == */zsh ]]; then
    SHELL_RC="$HOME/.zshrc"
  fi
  echo ""
  echo "Warning: $INSTALL_DIR is not on your PATH. Add it with:"
  echo "  echo 'export PATH=\"$INSTALL_DIR:\$PATH\"' >> $SHELL_RC && source $SHELL_RC"
fi
