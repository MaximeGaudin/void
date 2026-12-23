#!/usr/bin/env bash
# Tests the helper functions of scripts/build-install.sh without building or
# installing anything: only the function definitions are loaded. Works with
# macOS bash 3.2 and Linux bash 5. Exits non-zero on the first failure.
set -uo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
script="$here/../../scripts/build-install.sh"
RESTART_ARGS=()
for fn in daemon_pid_of daemon_restart_args; do
  eval "$(awk -v start="$fn() {" '$0 == start { p = 1 } p { print } p && $0 == "}" { exit }' "$script")"
done

failed=0
check() {
  if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1: got [$2] want [$3]"; failed=$((failed + 1)); fi
}
args_of() { daemon_restart_args "$1"; printf '%s|' "${RESTART_ARGS[@]}"; }

check "no command line" "$(args_of "")" "sync|start|--daemon|"
check "not a void sync" "$(args_of "/usr/bin/other --foo")" "sync|start|--daemon|"
check "all kept options" \
  "$(args_of "/opt/void --verbose --config /My Cfg/config.toml sync --daemon-inner --connectors slack --connectors gmail --allow-broken --clear")" \
  "--verbose|--config|/My Cfg/config.toml|sync|start|--daemon|--connectors|slack,gmail|--allow-broken|"
check "equals forms" "$(args_of "void --store=/s sync --daemon-inner --connectors=wa")" \
  "--store|/s|sync|start|--daemon|--connectors|wa|"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
mkdir -p "$tmp/store"
printf 'pid=4242' >"$tmp/store/LOCK.pid"
cat >"$tmp/with-pid" <<'SH'
#!/bin/sh
echo '{"data":{"daemon":{"running":true,"pid": 777}},"error":null}'
SH
cat >"$tmp/sidecar" <<SH
#!/bin/sh
echo '{"data":{"daemon":{"running":true},"log_file": "$tmp/store/void-sync.log"},"error":null}'
SH
chmod +x "$tmp/with-pid" "$tmp/sidecar"
check "pid from status" "$(daemon_pid_of "$tmp/with-pid")" "777"
check "pid from LOCK.pid" "$(daemon_pid_of "$tmp/sidecar")" "4242"
check "no binary" "$(daemon_pid_of "$tmp/missing")" ""

if [ "$failed" -ne 0 ]; then echo "$failed check(s) failed"; exit 1; fi
