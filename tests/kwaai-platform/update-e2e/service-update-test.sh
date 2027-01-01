#!/usr/bin/env bash
# End-to-end test of updating (#412), stopping and restarting (#414) a node run by
# launchd or systemd.
# Usage: service-update-test.sh <kwaainet labelled 0.7.6> [work dir] [case...]
# Cases: writable, readonly, plain (a plain daemon holds the lock while the
# service waits), about half a minute each; broken (as plain, but the service can
# never start a node), 2 minutes; and auto (about 6 minutes: the node's
# own first update check). Default: all but auto.
# Also: stop restart reconnect, and plain-stop plain-restart plain-reconnect (the
# same with a plain daemon holding the lock), nopid-stop nopid-restart (the PID
# file is missing), and plain-flags-restart (refused: the service would drop the
# daemon's flags), under half a minute each. No update,
# no download.
# The node has its own HOME, config and ports and joins no network. The service
# uses the real name, so this refuses to run where that service exists.
# On a Mac where launchd has that name disabled (`launchctl print-disabled
# gui/$(id -u)`), build with another label in service.rs and pass it as LABEL.
set -u; LABEL=${LABEL:-ai.kwaai.kwaainet}
SRC=${1:?path to the 0.7.6-labelled binary}; BASE=${2:-$HOME/kwsvc}; shift; [ $# -gt 0 ] && shift
[ $# = 0 ] && set -- writable readonly plain broken
[ -e "$BASE" ] && { echo "work dir $BASE already exists; remove it first"; exit 2; }
[ "$(id -u)" = 0 ] && { echo "run as a normal user: root can write anywhere"; exit 2; }
case "$("$SRC" --version)" in *0.7.6*) ;; *) echo "the binary must say 0.7.6"; exit 2;; esac
MAC=; [ "$(uname)" = Darwin ] && MAC=1
if [ $MAC ]; then
  { launchctl list $LABEL >/dev/null 2>&1 || [ -e "$HOME/Library/LaunchAgents/$LABEL.plist" ]; } && { echo "a real kwaainet service exists here; not touching it"; exit 2; }
else
  systemctl --user show-environment >/dev/null || { echo "no systemd user session"; exit 2; }
  systemctl --user cat kwaainet >/dev/null 2>&1 && { echo "a real kwaainet service exists here; not touching it"; exit 2; }
fi
mkdir -p "$BASE" && BASE=$(cd "$BASE" && pwd -P)   # as /proc and argv will show it
FAIL=0; check(){ if [ "$2" = "$3" ]; then echo "  PASS $1: $2"; else echo "  FAIL $1: got '$2', want '$3'"; FAIL=1; fi; }
exe_of(){ [ -n "$1" ] || return; if [ -e "/proc/$1/exe" ]; then readlink "/proc/$1/exe"; else lsof -a -p "$1" -d txt -Fn 2>/dev/null | sed -n 's/^n//p' | grep '/kwaainet' | head -1; fi; }
real(){ (cd "$(dirname "$1")" && echo "$(pwd -P)/$(basename "$1")"); }
svc_pid(){ if [ $MAC ]; then launchctl list $LABEL 2>/dev/null | sed -n 's/.*"PID" = \([0-9]*\);.*/\1/p'; else systemctl --user show -p MainPID --value kwaainet; fi; }
SVC=
svc_load(){ if [ $MAC ]; then launchctl load "$SVC"; else systemctl --user link "$SVC" 2>/dev/null; systemctl --user start kwaainet; fi; }
svc_unload(){ [ -n "$SVC" ] || return 0
  if [ $MAC ]; then launchctl unload "$SVC" 2>/dev/null; for _ in $(seq 60); do launchctl list $LABEL >/dev/null 2>&1 || break; sleep 0.5; done
  else systemctl --user stop kwaainet; systemctl --user disable kwaainet 2>/dev/null; systemctl --user daemon-reload; fi; SVC=; }
# The service's node, and a plain daemon: whatever still runs from this case.
cleanup(){ svc_unload; [ -n "${C:-}" ] && pkill -f "^$C/.*kwaainet run-node"; }
trap cleanup EXIT
nodes(){ pgrep -f "^$C/bin/kwaainet run-node" | tr '\n' ' ' | sed 's/ $//'; }
command_case(){
  K(){ env -i $VARS XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-}" DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-}" KWAAINET_NO_AUTO_UPDATE=1 "$C/bin/kwaainet" "$@"; }
  sleep 11   # past launchd's restart throttle
  case $1 in nopid-*) rm "$C/k/run/kwaainet.pid";; esac
  if [ $1 = plain-flags-restart ]; then
    K $CMD > "$C/cmd.log" 2>&1; check "restart is refused" $? 1; sleep 13
    check "the flag is named" "$(grep -c 'start --daemon --no-contribute' "$C/cmd.log")" 1
    check "the same node runs on" "$(cat "$C/k/run/kwaainet.pid")$(kill -0 "$OLD" && echo ' alive')" "$OLD alive"
    tail -2 "$C/cmd.log"; cleanup; sleep 2; return
  fi
  K $CMD > "$C/cmd.log" 2>&1; check "$CMD exit" $? 0; tail -n +4 "$C/cmd.log" | grep -v '^─'
  sleep 13   # past systemd's RestartSec
  if [ $CMD = stop ]; then
    check "nodes running" "$(nodes)" ""
    check "PID file" "$(cat "$C/k/run/kwaainet.pid" 2>/dev/null)" ""
    K service restart > "$C/start-again.log" 2>&1; check "service restart exit" $? 0
    for _ in $(seq 40); do [ -s "$C/k/run/kwaainet.pid" ] && break; sleep 0.5; done; sleep 2
  fi
  NEW=$(cat "$C/k/run/kwaainet.pid" 2>/dev/null)
  check "a new node is running" "$([ -n "$NEW" ] && [ "$NEW" != "$OLD" ] && kill -0 "$NEW" 2>/dev/null && echo yes)" yes
  check "it is the only one" "$(nodes)" "$NEW"
  check "it is the service's" "$(svc_pid)" "$NEW"
  [ $CMD != stop ] && check "$CMD names it" "$(grep -c "PID $NEW)" "$C/cmd.log")" 1
  cleanup; sleep 2
}
run_case(){ # name
  C=$BASE/$1; MODE=555; WANT=$C/home/.cargo/bin/kwaainet; AUTO=false; CMD=; PLAIN=; echo "== $1"
  case $1 in plain*|broken) PLAIN=1;; esac
  case $1 in *stop|*restart|*reconnect) CMD=${1##*-};; esac
  [ "$1" != writable ] && [ "$1" != plain ] && [ "$1" != broken ] && [ -z "$CMD" ] || { MODE=755; WANT=$C/bin/kwaainet; }; [ "$1" = auto ] && AUTO=true
  mkdir -p "$C/bin" "$C/home/.cargo" "$C/k/logs" "$C/tmp"; cp "$SRC" "$C/bin/kwaainet"
  cat > "$C/k/config.yaml" <<Y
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
  auto_update: $AUTO
Y
  VARS="HOME=$C/home TMPDIR=$C/tmp KWAAINET_HOME=$C/k KWAAINET_SOCKET=$C/k/c.sock KWAAINET_GRPC_PORT=0 PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
  LOG=$C/k/logs/kwaainet.log
  if [ $MAC ]; then SVC=$C/home/Library/LaunchAgents/$LABEL.plist; mkdir -p "$(dirname "$SVC")"
    { echo '<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict><key>Label</key><string>'$LABEL'</string>'
      echo "<key>ProgramArguments</key><array><string>$C/bin/kwaainet</string><string>run-node</string></array>"
      echo '<key>EnvironmentVariables</key><dict>'; for v in $VARS; do echo "<key>${v%%=*}</key><string>${v#*=}</string>"; done; echo '</dict>'
      echo "<key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>StandardOutPath</key><string>$LOG</string><key>StandardErrorPath</key><string>$LOG</string></dict></plist>"; } > "$SVC"
  else SVC=$C/home/.config/systemd/user/kwaainet.service; mkdir -p "$(dirname "$SVC")"
    { echo '[Service]'; echo "ExecStart=$C/bin/kwaainet run-node"; for v in $VARS; do echo "Environment=$v"; done
      echo Restart=always; echo RestartSec=10; echo "StandardOutput=append:$LOG"; echo "StandardError=append:$LOG"; } > "$SVC"; fi
  if [ $PLAIN ]; then env -i $VARS KWAAINET_NO_AUTO_UPDATE=1 "$C/bin/kwaainet" start --daemon $([ $1 = plain-flags-restart ] && echo --no-contribute) > "$C/start.log" 2>&1
    for _ in $(seq 60); do grep -q 'node running' "$LOG" 2>/dev/null && break; sleep 0.5; done; fi
  [ $1 = broken ] && { sed "s#$C/k<#/dev/null/k<#; s#KWAAINET_HOME=$C/k\$#KWAAINET_HOME=/dev/null/k#" "$SVC" > "$SVC.new" && mv "$SVC.new" "$SVC"; }
  svc_load; for _ in $(seq 60); do grep -q 'node running' "$LOG" 2>/dev/null && break; sleep 0.5; done
  OLD=$(cat "$C/k/run/kwaainet.pid" 2>/dev/null); check "the node is the old binary" "$(exe_of "$OLD")" "$(real "$C/bin/kwaainet")"
  [ "$(exe_of "$OLD")" = "$(real "$C/bin/kwaainet")" ] || { echo "the node did not start; stopping here"; exit 1; }
  chmod $MODE "$C/bin"
  if [ $CMD ]; then command_case $1; return; fi
  if [ $1 = auto ]; then
    for _ in $(seq 480); do [ -x "$WANT" ] && [ "$(grep -c 'KwaaiNet node starting' "$LOG")" -gt 1 ] && break; sleep 1; done; sleep 15
  else
    sleep 11   # past launchd's restart throttle, as on a node that has been up a while
    env -i $VARS XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-}" DBUS_SESSION_BUS_ADDRESS="${DBUS_SESSION_BUS_ADDRESS:-}" KWAAINET_NO_AUTO_UPDATE=1 "$C/bin/kwaainet" update > "$C/update.log" 2>&1; echo "  update exit=$?"
    if [ $1 = broken ]; then
      check "update says the service failed" "$(grep -c 'service restart failed' "$C/update.log")" 1
      check "update claims no success" "$(grep -c 'Updated to' "$C/update.log")" 0
      for _ in $(seq 60); do NOW=$(cat "$C/k/run/kwaainet.pid" 2>/dev/null); [ -n "$NOW" ] && [ "$NOW" != "$OLD" ] && break; sleep 0.5; done; sleep 2
      check "the daemon is back, on the installed binary" "$(exe_of "$NOW")" "$(real "$WANT")"
      check "and is a new process" "$([ "$NOW" != "$OLD" ] && kill -0 "$NOW" && echo yes)" yes
      sed -n '/Installing v/,$p' "$C/update.log"; cleanup; sleep 3; return
    fi
    NOW=$(cat "$C/k/run/kwaainet.pid" 2>/dev/null)
    check "the new node is up when update returns" "$([ -n "$NOW" ] && [ "$NOW" != "$OLD" ] && kill -0 "$NOW" 2>/dev/null && echo yes)" yes
    check "update reports the service restart" "$(grep -c 'service is running it' "$C/update.log")" 1
    sleep 12   # let a second node, if one was started, fight for the lock
  fi
  NEW=$(cat "$C/k/run/kwaainet.pid" 2>/dev/null)
  V=$("$WANT" --version 2>/dev/null | awk '{print $2}')
  check "a newer version is installed" "$([ -n "$V" ] && [ "$V" != 0.7.6 ] && echo yes)" yes
  check "a node is running" "$([ -n "$NEW" ] && kill -0 "$NEW" 2>/dev/null && echo yes)" yes
  check "it is the installed binary" "$(exe_of "$NEW")" "$(real "$WANT")"
  check "the service, not a stray node, runs it" "$(svc_pid)" "$NEW"
  check "running version" "$(sed $'s/\x1b\\[[0-9;]*m//g' "$LOG" | grep -o 'name=[^ ]*/v[0-9.]*' | tail -1 | sed 's/.*\/v//')" "$V"
  [ $1 = auto ] && check "the service kept its node" "$NEW" "$OLD"
  [ $1 != plain ] && check "node starts" "$(grep -c 'KwaaiNet node starting' "$LOG")" 2
  [ $1 != plain ] && check "refused second nodes" "$(grep -c 'another KwaaiNet node is running' "$LOG")" 0
  # What a reboot would start.
  check "service file names the installed binary" "$(grep -c "$WANT" "$SVC")" 1
  [ -f "$C/update.log" ] && sed -n '/Installing v/,$p' "$C/update.log"
  chmod 755 "$C/bin"; svc_unload; sleep 1; pgrep -f "$C/" >/dev/null && { echo "  FAIL still running: $(pgrep -fl "$C/")"; FAIL=1; }
}
for c in "$@"; do run_case "$c"; done
echo; [ $FAIL = 0 ] && echo "ALL PASS" || echo "FAILURES ABOVE (logs in $BASE)"; exit $FAIL
