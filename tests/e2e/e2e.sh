#!/bin/bash
# End-to-end test with real packets in Linux network namespaces.
#
# Topology: namespace sdh-r runs the proxy; clients sdh-a/sdh-b/sdh-c each sit in
# their own subnet (10.1/10.2/10.3.0.0/24), connected to sdh-r via veth pairs
# ra/rb/rc - the same situation as VLANs on a LAN-party router.
#
# usage: sudo tests/e2e/e2e.sh <path-to-sdh-proxy-binary>
# Needs root, iproute2, ethtool, tcpdump, python3. Works with the Rust and C binary.
set -u
BIN=$(realpath "${1:?usage: e2e.sh <sdh-proxy binary>}")
HERE=$(cd "$(dirname "$0")" && pwd)
W=$(mktemp -d)
NS="sdh-r sdh-a sdh-b sdh-c"
PASS=0
FAIL=0
LISTENERS=()
PROXY=

cleanup() {
  [ -n "$PROXY" ] && kill "$PROXY" 2>/dev/null
  for p in "${LISTENERS[@]}"; do kill "$p" 2>/dev/null; done
  wait 2>/dev/null
  for n in $NS; do ip netns del "$n" 2>/dev/null; done
}
trap cleanup EXIT

check() { # name expected actual
  if [ "$2" == "$3" ]; then
    echo "  PASS  $1 (=$3)"; PASS=$((PASS + 1))
  else
    echo "  FAIL  $1: expected $2, got $3"; FAIL=$((FAIL + 1))
  fi
}

setup() {
  for n in $NS; do ip netns del "$n" 2>/dev/null; done
  ip netns add sdh-r
  ip -n sdh-r link set lo up
  local i=1
  for c in a b c; do
    local n=sdh-$c
    ip netns add $n
    ip link add r$c netns sdh-r type veth peer name eth0 netns $n
    ip -n sdh-r addr add 10.$i.0.1/24 dev r$c
    ip -n sdh-r link set r$c up
    ip -n $n addr add 10.$i.0.2/24 dev eth0
    ip -n $n link set eth0 up
    ip -n $n link set lo up
    ip -n $n route add default via 10.$i.0.1
    # veth leaves UDP checksums "partial" with TX offload on; the proxy forwards
    # frames as captured, so receivers would drop them. Real NICs fill them in.
    ip netns exec $n ethtool -K eth0 tx off >/dev/null
    i=$((i + 1))
  done
}

cnt() { grep -c " $2-" "$W/recv-$1.txt" 2>/dev/null || true; }
send() { ip netns exec "sdh-$1" python3 -I "$HERE/send.py" "${@:2}"; }

start_listeners() { # phase
  LISTENERS=()
  for c in a b c; do
    rm -f "$W/recv-$c.txt"
    ip netns exec sdh-$c python3 -I "$HERE/recv.py" "$W/recv-$c.txt" 27015 6111 6112 9999 &
    LISTENERS+=($!)
    ip netns exec sdh-$c tcpdump -l -n -Q in -i eth0 udp >"$W/tcpdump-$1-$c.txt" 2>/dev/null &
    LISTENERS+=($!)
  done
  for c in a b c; do
    for _ in $(seq 50); do [ -e "$W/recv-$c.txt" ] && break; sleep 0.1; done
  done
  sleep 1 # tcpdump startup
}

stop_listeners() {
  sleep 0.3
  for p in "${LISTENERS[@]}"; do kill "$p" 2>/dev/null; done
  for p in "${LISTENERS[@]}"; do wait "$p" 2>/dev/null; done
  LISTENERS=()
}

start_proxy() { # phase args...
  local phase=$1; shift
  ip netns exec sdh-r "$BIN" "$@" >"$W/proxy-$phase.log" 2>&1 &
  PROXY=$!
  sleep 1
  if ! kill -0 "$PROXY" 2>/dev/null; then
    echo "  FAIL  proxy did not start:"; sed 's/^/    /' "$W/proxy-$phase.log"
    FAIL=$((FAIL + 1)); PROXY=
  fi
}

stop_proxy() {
  [ -z "$PROXY" ] && return
  local t0 rc ms
  t0=$(date +%s%N)
  kill -TERM "$PROXY"; wait "$PROXY"; rc=$?
  ms=$((($(date +%s%N) - t0) / 1000000))
  PROXY=
  check "SIGTERM -> exit code 0" 0 $rc
  check "shutdown within 2s" yes "$([ $ms -lt 2000 ] && echo yes || echo no)"
}

cd "$W"
printf "ra\nrb\nrc\n" >interfaces
printf "27015\n6110-6112\n" >ports
cat >rewrite.conf <<EOF
[interfaces]
ra
rb
rc
[ports]
27015
6110-6112
[settings]
rate_limit = no
rewrite_broadcast = yes
debug = yes
EOF
sed 's/rewrite_broadcast = yes/rewrite_broadcast = no/' rewrite.conf >norewrite.conf

echo "=== e2e: $BIN ==="
setup

echo "-- Phase 1: config file, no rate limit, rewrite on"
start_listeners p1
start_proxy p1 -c "$W/rewrite.conf"
send a 255.255.255.255 27015 3 0.05 t1
send a 10.1.0.255 27015 2 0.05 t2
send a 255.255.255.255 9999 2 0.05 t3
send a 10.1.0.1 27015 2 0.05 t4
send b 255.255.255.255 6111 2 0.05 t5
stop_listeners
stop_proxy
check "global broadcast a->b" 3 "$(cnt b t1)"
check "global broadcast a->c" 3 "$(cnt c t1)"
check "not reflected back into a" 0 "$(grep -c '10.1.0.2.40000 > .*27015' "$W/tcpdump-p1-a.txt")"
check "directed broadcast rewritten, b receives" 2 "$(cnt b t2)"
check "directed broadcast rewritten, c receives" 2 "$(cnt c t2)"
check "dst on wire in b is 255.255.255.255" 5 "$(grep -c '10.1.0.2.40000 > 255.255.255.255.27015' "$W/tcpdump-p1-b.txt")"
check "non-whitelisted port dropped (b)" 0 "$(cnt b t3)"
check "non-whitelisted port dropped (c)" 0 "$(cnt c t3)"
check "unicast not forwarded (b)" 0 "$(cnt b t4)"
check "port range 6110-6112 b->a" 2 "$(cnt a t5)"
check "port range 6110-6112 b->c" 2 "$(cnt c t5)"
check "source IP preserved" yes "$(grep -q '^27015 10.1.0.2 t1-0' "$W/recv-b.txt" && echo yes || echo no)"

echo "-- Phase 2: legacy flags -p/-i, rate limit -r (1000ms), stats -l"
start_listeners p2
start_proxy p2 -p "$W/ports" -i "$W/interfaces" -r -l
send a 255.255.255.255 27015 5 0.05 t6 # burst inside one window -> 1
send c 255.255.255.255 27015 1 0 t7    # other source IP -> own bucket
sleep 1.5
send a 255.255.255.255 27015 1 0 t8    # window expired -> forwarded again
send a 255.255.255.255 6112 1 0 t9     # same source, other port -> own bucket
stop_listeners
stop_proxy
check "burst of 5 limited to 1 (b)" 1 "$(cnt b t6)"
check "burst of 5 limited to 1 (c)" 1 "$(cnt c t6)"
check "other source not limited (a)" 1 "$(cnt a t7)"
check "forwarded again after window (b)" 1 "$(cnt b t8)"
check "other port has own bucket (b)" 1 "$(cnt b t9)"
check "stats: RX" RX:8 "$(grep '^RX:' "$W/sdh.stat" 2>/dev/null)"
check "stats: TX" TX:4 "$(grep '^TX:' "$W/sdh.stat" 2>/dev/null)"
check "stats: DROP" DROP:4 "$(grep '^DROP:' "$W/sdh.stat" 2>/dev/null)"

echo "-- Phase 3: rewrite off"
start_listeners p3
start_proxy p3 -c "$W/norewrite.conf"
send a 10.1.0.255 27015 2 0.05 t10
stop_listeners
stop_proxy
check "directed broadcast forwarded unchanged (b)" 2 "$(grep -c '> 10.1.0.255.27015' "$W/tcpdump-p3-b.txt")"

echo "-- Phase 4: burst of 5000 packets, no rate limit"
rm -f "$W/sdh.stat"
start_proxy p4 -p "$W/ports" -i "$W/interfaces" -l
send a 255.255.255.255 27015 5000 0 t11
sleep 11 # stats are written every 10s and on exit
stop_proxy
check "burst: all received" RX:5000 "$(grep '^RX:' "$W/sdh.stat" 2>/dev/null)"
check "burst: all forwarded" TX:5000 "$(grep '^TX:' "$W/sdh.stat" 2>/dev/null)"

echo "=== e2e: $PASS passed, $FAIL failed ==="
if [ "$FAIL" -ne 0 ]; then
  for f in "$W"/proxy-*.log; do echo "--- $f"; tail -n 30 "$f"; done
  exit 1
fi
