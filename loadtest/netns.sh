#!/usr/bin/env bash
# Gives each load-test participant its own network namespace with a limited
# home-style connection, so uplink bandwidth becomes part of the test.
#
#   sudo loadtest/netns.sh up 8 --up 10mbit --down 50mbit --delay 20ms
#   node loadtest/run.mjs --netns --sizes 2,3,4,5,6
#   sudo loadtest/netns.sh down 8
#
# Namespace vtI has address 10.77.0.(10+I) on bridge vtbr0 (host side
# 10.77.0.1, where the signaling server is reached). The delay applies to
# each direction, so two participants see a round trip of 4 x delay.
set -euo pipefail

BRIDGE=vtbr0
action=${1:?usage: netns.sh up|down COUNT [--up RATE] [--down RATE] [--delay TIME]}
count=${2:?how many participants}
shift 2
up=10mbit down=50mbit delay=20ms
while (($#)); do
  case $1 in
    --up) up=$2 ;;
    --down) down=$2 ;;
    --delay) delay=$2 ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
  shift 2
done

add_participant() {
  local i=$1 ns=vt$1 host=vt$1h
  ip netns add "$ns"
  ip link add "$host" type veth peer name eth0 netns "$ns"
  ip link set "$host" master "$BRIDGE" up
  ip -n "$ns" link set lo up
  ip -n "$ns" addr add "10.77.0.$((10 + i))/24" dev eth0
  ip -n "$ns" link set eth0 up
  ip -n "$ns" route add default via 10.77.0.1
  # Uplink: delay, then a rate limit, on what the participant sends.
  tc -n "$ns" qdisc add dev eth0 root handle 1: netem delay "$delay"
  tc -n "$ns" qdisc add dev eth0 parent 1: handle 2: tbf rate "$up" burst 32kb latency 100ms
  # Downlink: delay and rate limit on what the bridge delivers to it.
  tc qdisc add dev "$host" root handle 1: netem delay "$delay"
  tc qdisc add dev "$host" parent 1: handle 2: tbf rate "$down" burst 64kb latency 100ms
}

case $action in
  up)
    ip link add "$BRIDGE" type bridge
    ip addr add 10.77.0.1/24 dev "$BRIDGE"
    ip link set "$BRIDGE" up
    # Let participants reach each other even where bridged traffic passes
    # through iptables (br_netfilter, e.g. with Docker installed).
    iptables -I FORWARD -i "$BRIDGE" -o "$BRIDGE" -j ACCEPT
    for ((i = 0; i < count; i++)); do add_participant "$i"; done
    echo "$count participants: up $up, down $down, delay $delay each way"
    ;;
  down)
    for ((i = 0; i < count; i++)); do ip netns del "vt$i" 2>/dev/null || true; done
    iptables -D FORWARD -i "$BRIDGE" -o "$BRIDGE" -j ACCEPT 2>/dev/null || true
    ip link del "$BRIDGE" 2>/dev/null || true
    ;;
  *) echo "unknown action $action" >&2; exit 2 ;;
esac
