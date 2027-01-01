#!/usr/bin/env bash
# End-to-end test of `kwaainet update` restarting the binary it installed (#333, #382).
# Usage: update-test.sh <kwaainet built from the fix, labelled 0.7.6> [work dir]
# Everything lives in the work dir: its own HOME, config, socket and ports. It
# joins no network and does not touch an installed kwaainet or its node.
set -u
SRC=${1:?path to the 0.7.6-labelled binary}; BASE=${2:-$HOME/kwu}
[ -e "$BASE" ] && { echo "work dir $BASE already exists; remove it first"; exit 2; }
[ "$(id -u)" = 0 ] && { echo "run as a normal user: root can write anywhere"; exit 2; }
case "$("$SRC" --version)" in *0.7.6*) ;; *) echo "the binary must say 0.7.6"; exit 2;; esac
FAIL=0; check(){ if [ "$2" = "$3" ]; then echo "  PASS $1: $2"; else echo "  FAIL $1: got '$2', want '$3'"; FAIL=1; fi; }
exe_of(){ if [ -e "/proc/$1/exe" ]; then readlink "/proc/$1/exe"; else lsof -a -p "$1" -d txt -Fn | sed -n 's/^n//p' | grep '/kwaainet$' | head -1; fi; }
real(){ (cd "$(dirname "$1")" && echo "$(pwd -P)/$(basename "$1")"); }
run_case(){ # name, bin dir mode, expected dir
  C=$BASE/$1; mkdir -p "$C/bin" "$C/other" "$C/home/.cargo" "$C/k" "$C/tmp"; echo "== $1"
  cp "$SRC" "$C/bin/kwaainet"; cp "$SRC" "$C/other/kwaainet"   # a different copy, first on PATH
  cat > "$C/k/config.yaml" <<'Y'
announce_self: false
initial_peers: []
trusted_relays: []
enable_upnp: false
enable_mdns: false
port: 0
grpc_port: 0
vpk_enabled: false
ollama_manage: false
ollama_port: 1
no_relay: true
decentralized_dht: false
health_monitoring:
  enabled: false
  api_endpoint: http://127.0.0.1:1/
contribute:
  storage: false
  shards: false
  auto_update: false
Y
  K(){ env -i HOME="$C/home" PATH="$C/other:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin" TMPDIR="$C/tmp" KWAAINET_HOME="$C/k" \
       KWAAINET_SOCKET="$C/k/c.sock" KWAAINET_GRPC_PORT=0 KWAAINET_NO_AUTO_UPDATE=1 "$@"; }
  K "$C/bin/kwaainet" start --daemon --no-contribute > "$C/start.log" 2>&1
  for _ in $(seq 40); do [ -s "$C/k/run/kwaainet.pid" ] && grep -q 'node running' "$C"/k/logs/*.log 2>/dev/null && break; sleep 0.5; done
  OLD=$(cat "$C/k/run/kwaainet.pid" 2>/dev/null); check "node started from the old binary" "$(exe_of "$OLD")" "$(real "$C/bin/kwaainet")"
  chmod "$2" "$C/bin"
  K "$C/bin/kwaainet" update --force > "$C/update.log" 2>&1; echo "  update exit=$?"
  NEW=; for _ in $(seq 60); do NEW=$(cat "$C/k/run/kwaainet.pid" 2>/dev/null); [ -n "$NEW" ] && [ "$NEW" != "$OLD" ] && kill -0 "$NEW" 2>/dev/null && break; sleep 0.5; done; sleep 2
  WANT=$3/kwaainet
  check "daemon runs the installed binary" "$(exe_of "$NEW")" "$(real "$WANT")"
  check "installed version" "$("$WANT" --version | awk '{print $2}')" "0.7.7"
  check "the other copy on PATH is untouched" "$("$C/other/kwaainet" --version | awk '{print $2}')" "0.7.6"
  check "work directories left" "$(find "$C/bin" "$3" -maxdepth 1 -name '.kwaainet-*' | wc -l | tr -d ' ')" "0"
  [ "$2" = 555 ] && check "warns about the old copy" "$(grep -c 'still the old one' "$C/update.log")" "1"
  [ "$2" = 755 ] && check "no stale-copy warning" "$(grep -c 'still the old one' "$C/update.log")" "0"
  ls "$3" | tr '\n' ' '; echo; sed -n '/Installing v/,$p' "$C/update.log"
  chmod 755 "$C/bin"; K "$WANT" stop > "$C/stop.log" 2>&1
  for _ in $(seq 24); do kill -0 "$NEW" 2>/dev/null || break; sleep 0.5; done; kill -0 "$NEW" 2>/dev/null && { echo "  FAIL node $NEW still running"; FAIL=1; }
}
run_case writable 755 "$BASE/writable/bin"
run_case readonly 555 "$BASE/readonly/home/.cargo/bin"
echo; [ $FAIL = 0 ] && echo "ALL PASS" || echo "FAILURES ABOVE (logs in $BASE)"; exit $FAIL
