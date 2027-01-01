#!/usr/bin/env bash
# Checks that bakeoff.sh reaches each arm through that arm's own
# KWAAINET_HOME, and refuses two arms that share one. `p2p info`, `p2p peers`
# and `p2p probe` find their node through KWAAINET_HOME, so arms told apart
# by KWAAINET_SOCKET alone would all be answered by one node.
#
# It runs no node: each arm's binary is a stub that answers `p2p info` with a
# peer id derived from the KWAAINET_HOME it was given.
#
# Usage: bash tests/kwaai-network/bakeoff/test_bakeoff_arms.sh [path/to/bakeoff.sh]
set -uo pipefail

HERE=$(cd "$(dirname "$0")" && pwd)
BAKEOFF=${1:-$HERE/bakeoff.sh}
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
fail=0

cat > "$T/kwaainet" <<'STUB'
#!/usr/bin/env bash
if [ "$1 $2" = "p2p info" ]; then
    case "${KWAAINET_HOME:-}" in
        */home-a) echo "Peer ID: 12D3KooAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA" ;;
        */home-b) echo "Peer ID: 12D3KooBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB" ;;
        *)        echo "Peer ID: 12D3KooAMBIENTAMBIENTAMBIENTAMBIENTAMBIENTAMBIENT" ;;
    esac
fi
exit 0
STUB
chmod +x "$T/kwaainet"
printf 'os\tname\t12D3KooTARGET\n' > "$T/targets.tsv"

# Each arm's own home reaches its own node.
printf 'a\t/tmp/a.sock\t%s\t-\t%s\nb\t/tmp/b.sock\t%s\t-\t%s\n' \
    "$T/kwaainet" "$T/home-a" "$T/kwaainet" "$T/home-b" > "$T/arms.tsv"
out=$(env -u KWAAINET_HOME bash "$BAKEOFF" --arms "$T/arms.tsv" --targets "$T/targets.tsv" \
      --rounds 0 --out "$T/out" 2>&1)
for want in "arm a peer id: 12D3KooAAAA" "arm b peer id: 12D3KooBBBB"; do
    if ! printf '%s' "$out" | grep -qF "$want"; then
        echo "FAIL: expected '$want' in:"; printf '%s\n' "$out"; fail=1
    fi
done

# Two arms on the ambient home are refused before anything runs.
printf 'a\t/tmp/a.sock\t%s\t-\nb\t/tmp/b.sock\t%s\t-\n' \
    "$T/kwaainet" "$T/kwaainet" > "$T/shared.tsv"
out=$(bash "$BAKEOFF" --arms "$T/shared.tsv" --targets "$T/targets.tsv" \
      --rounds 0 --out "$T/out2" 2>&1)
rc=$?
if [ "$rc" -ne 2 ] || ! printf '%s' "$out" | grep -q "two arms share the home"; then
    echo "FAIL: arms sharing a home were not refused (exit $rc):"; printf '%s\n' "$out"; fail=1
fi

[ "$fail" -eq 0 ] && echo "PASS: bakeoff arms are selected by their own KWAAINET_HOME"
exit "$fail"
