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
# again afterwards, with the arguments it was running with.
DAEMON_WAS_RUNNING=0
RESTART_ARGS=()

# PID of the sync daemon `$1` would stop, or nothing: `sync --status` reads
# it from `<store>/LOCK` (or `LOCK.pid`); the files are read directly when
# the status has no PID but names the store (through its log file).
daemon_pid_of() {
  local status pid="" store f
  status="$("$1" sync --status 2>/dev/null || true)"
  pid="$(printf '%s\n' "$status" | sed -n 's/.*"pid": *\([0-9][0-9]*\).*/\1/p' | head -n 1)"
  if [ -z "$pid" ]; then
    store="$(printf '%s\n' "$status" | sed -n 's/.*"log_file": *"\(.*\)\/void-sync\.log".*/\1/p' | head -n 1)"
    if [ -n "$store" ]; then
      for f in "$store/LOCK.pid" "$store/LOCK"; do
        if [ -r "$f" ]; then
          pid="$(sed -n 's/^\(pid=\)\{0,1\}\([0-9][0-9]*\).*/\2/p' "$f" | head -n 1)"
          [ -n "$pid" ] && break
        fi
      done
    fi
  fi
  printf '%s' "$pid"
}

# Fill RESTART_ARGS from a daemon command line (`ps -o args=`, so arguments
# are joined with spaces): keep `--verbose`, `--config`, `--store`,
# `--connectors` and `--allow-broken`, never `--clear*`. A path value runs
# until the next option or `sync`, so paths with spaces survive. Without a
# readable void sync command line, fall back to `sync start --daemon`.
daemon_restart_args() {
  local cmdline="$1" tok opt="" val="" connectors="" allow_broken=0 want_connectors=0
  local -a globals=() toks=()
  RESTART_ARGS=(sync start --daemon)
  case " $cmdline " in
    *" sync "*) ;;
    *) return 0 ;;
  esac
  read -r -a toks <<<"$cmdline" || true
  for tok in "${toks[@]}" --end; do
    if [ -n "$opt" ]; then
      case "$tok" in
        -*|sync)
          if [ -n "$val" ]; then globals+=("$opt" "$val"); fi
          opt=""
          val=""
          ;;
        *)
          val="${val:+$val }$tok"
          continue
          ;;
      esac
    fi
    if [ "$want_connectors" -eq 1 ]; then
      want_connectors=0
      case "$tok" in
        -*) ;;
        *) connectors="${connectors:+$connectors,}$tok"; continue ;;
      esac
    fi
    case "$tok" in
      --verbose|-v) globals+=(--verbose) ;;
      --config|--store) opt="$tok" ;;
      --config=*|--store=*) opt="${tok%%=*}"; val="${tok#*=}" ;;
      --allow-broken) allow_broken=1 ;;
      --connectors) want_connectors=1 ;;
      --connectors=*) connectors="${connectors:+$connectors,}${tok#*=}" ;;
    esac
  done
  [ -n "$connectors" ] && RESTART_ARGS+=(--connectors "$connectors")
  [ "$allow_broken" -eq 1 ] && RESTART_ARGS+=(--allow-broken)
  RESTART_ARGS=("${globals[@]+"${globals[@]}"}" "${RESTART_ARGS[@]}")
  return 0
}

stop_daemon_with() {
  local pid cmdline=""
  pid="$(daemon_pid_of "$1")"
  if [ -n "$pid" ]; then
    cmdline="$(ps -o args= -p "$pid" 2>/dev/null || true)"
  fi
  if "$1" sync --stop 2>&1 | grep -q "Sync daemon stopped"; then
    if [ "$DAEMON_WAS_RUNNING" -eq 0 ]; then
      daemon_restart_args "$cmdline"
    fi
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
  echo "    $BIN_NAME ${RESTART_ARGS[*]}"
  "$DEST" "${RESTART_ARGS[@]}" || echo "Warning: could not restart the sync daemon; run \`void sync start --daemon\`." >&2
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
